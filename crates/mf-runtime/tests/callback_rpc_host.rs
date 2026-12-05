#![cfg(all(unix, feature = "callback-host"))]

use mf_runtime::{
    StreamCancellation,
    callback::{CallbackSites, HostCallback, HostCallbacks},
    callback_rpc::{Grant, HostSession, LAUNCH_ENV, host::Listener},
};
use std::{
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};

fn grant(command: &Command) -> Grant {
    let encoded = command
        .get_envs()
        .find(|(key, _)| *key == LAUNCH_ENV)
        .unwrap()
        .1
        .unwrap();
    serde_json::from_str(encoded.to_str().unwrap()).unwrap()
}

#[test]
fn empty_grants_clear_inherited_authority_and_unknown_sites_fail_before_spawn() {
    let mut command = Command::new("true");
    command.env(LAUNCH_ENV, "inherited");
    let sites = CallbackSites::new();
    assert!(
        Listener::prepare_session(&mut command, &sites, HostSession::default())
            .unwrap()
            .is_none()
    );
    assert!(
        command
            .get_envs()
            .any(|(key, val)| key == LAUNCH_ENV && val.is_none())
    );
    let session = HostSession {
        callbacks: [("unknown".into(), HostCallback::new(|_, _| unreachable!()))].into(),
        ..Default::default()
    };
    assert!(Listener::prepare_session(&mut command, &sites, session).is_err());
}

#[test]
fn hosted_inputs_are_prepared_before_spawn_and_absent_from_the_environment() {
    use mf_runtime::WorkflowArguments;
    let mut command = Command::new("true");
    let prepare = |command: &mut Command, value: String| {
        Listener::prepare_session(
            command,
            &Default::default(),
            HostSession {
                inputs: Some(mf_runtime::callback_rpc::HostedInputs {
                    arguments: WorkflowArguments([("key".into(), value.clone().into())].into()),
                    portals: [("portal".into(), value.into())].into(),
                }),
                ..Default::default()
            },
        )
    };
    let listener = prepare(&mut command, "not-in-the-launch-grant".into())
        .unwrap()
        .unwrap();
    let config = grant(&command);
    assert!(
        config.io.inputs
            && !config.io.output
            && !config.io.diagnostics
            && config.bindings.is_empty()
    );
    assert!(
        !serde_json::to_string(&config)
            .unwrap()
            .contains("not-in-the-launch-grant")
    );
    drop(listener);
    let mut ignored = Command::new("true");
    let listener = Listener::prepare_session(
        &mut ignored,
        &Default::default(),
        HostSession {
            output: Some(Box::new(|_, _| unreachable!())),
            ..Default::default()
        },
    )
    .unwrap()
    .unwrap();
    let mut child = ignored.spawn().unwrap();
    let server = listener
        .start(child.id(), &Default::default(), |_| {})
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert!(
        server
            .finish()
            .unwrap_err()
            .to_string()
            .contains("without completing hosted I/O")
    );
    assert!(!config.socket.parent().unwrap().exists());
    // Hosted values already live in host memory, so the argument transport budget does not
    // apply; only the frame envelope bounds what the runner pulls.
    let listener = prepare(
        &mut command,
        "x".repeat(2 * mf_runtime::MAX_WORKFLOW_INPUT_BYTES),
    )
    .unwrap()
    .unwrap();
    let oversized = grant(&command);
    assert!(oversized.io.inputs && oversized.bindings.is_empty());
    drop(listener);
}

#[test]
fn the_runtime_authenticates_the_launched_pid_and_owns_the_listener_lifetime() {
    let sites = [("lookup".into(), vec!["site".into()])].into();
    let (sent, received) = mpsc::channel();
    let handlers: HostCallbacks = [(
        "lookup".into(),
        HostCallback::new(move |args, _| {
            sent.send(args.0["key"].as_str().unwrap().to_owned())
                .unwrap();
            Ok(mf_runtime::Outputs::from([("value".into(), "bound".into())]).into())
        }),
    )]
    .into();
    let mut command = Command::new("python3");
    command.args(["-c", r#"
import json, os, socket, stat
launch = json.loads(os.environ['MF_RUNNER_RPC_V1'])
path = launch['socket']
assert launch == {'parent': os.getppid(), 'socket': path, 'bindings': ['lookup']}
assert stat.S_IMODE(os.stat(os.path.dirname(path)).st_mode) == 0o700
def peer():
    s = socket.socket(socket.AF_UNIX)
    s.settimeout(5)
    s.connect(path)
    return s.makefile('rwb', buffering=0)
def call(s, key, n):
    s.write(json.dumps(dict(id=n, binding='lookup', args=dict(values=dict(key=key)))).encode()+b'\n')
pid = os.fork()
if pid == 0:
    try:
        s = peer(); call(s, 'descendant', 1); assert not s.readline()
    except (ConnectionResetError, BrokenPipeError):
        pass
    os._exit(0)
assert os.waitpid(pid, 0)[1] == 0
s = peer(); call(s, 'runner', 1)
assert json.loads(s.readline()) == dict(id=1, value=dict(values=dict(value='bound')))
assert not os.path.exists(path)
print('{"binding":"business data"}')
call(s, 'bad id', 1)
assert not s.readline()
"#]).stdout(Stdio::piped());
    let session = || HostSession {
        callbacks: handlers.clone(),
        ..Default::default()
    };
    let listener = Listener::prepare_session(&mut command, &sites, session())
        .unwrap()
        .unwrap();
    let child = command.spawn().unwrap();
    let (errors, reported) = mpsc::channel();
    let server = listener
        .start(child.id(), &StreamCancellation::default(), move |err| {
            errors.send(err).unwrap()
        })
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"{\"binding\":\"business data\"}\n");
    assert!(
        reported
            .recv_timeout(Duration::from_secs(2))
            .unwrap()
            .to_string()
            .contains("out-of-order")
    );
    drop(server);
    assert_eq!(received.try_iter().collect::<Vec<_>>(), ["runner"]);

    let mut command = Command::new("true");
    let listener = Listener::prepare_session(&mut command, &sites, session())
        .unwrap()
        .unwrap();
    let path = grant(&command).socket;
    let mut child = command.spawn().unwrap();
    let server = listener
        .start(child.id(), &Default::default(), |_| {
            panic!("cancelled listener failed")
        })
        .unwrap();
    assert!(child.wait().unwrap().success());
    drop(server);
    assert!(!path.parent().unwrap().exists());
}
