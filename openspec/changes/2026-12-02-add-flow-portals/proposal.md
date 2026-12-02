## Why

Call-scoped policy currently reaches a nested Flow only through explicit parameters. Every middle
Flow must forward it, which couples library Flows to values they neither read nor own. Workflow
variables cannot help: they are invocation-local, so a child cannot observe its caller's state.

## What Changes

- Add definition version `2026-12-02` and a definition-level `portals` list of named, typed,
  read-only values.
- Inject one canonical synthetic `%portal` source instead of requiring a declaration node.
- Supply values out of band through the execution context; nested calls inherit them automatically.
- Keep middle Flows unchanged: no forwarding parameter, no configuration, no extra line.
- Support an optional declared `default` for portals a host may omit.
- Skip an absent required portal output so its reader fails explicitly with the portal name.
- Validate supplied and default values against the declared type before publication.
- Reject the field in earlier versions, in container bodies, and for authored source nodes.

## Non-goals

Flow-level portal providers, per-call overrides, writes, typed inheritance into child parameters,
persistence, and portal declarations on streaming roots are not included. A middle Flow cannot replace a value for one
child only; a nested call inherits the whole installed map.

## Capabilities

### New Capabilities

- `workflow-portals`: host-supplied read-only values that descendant invocations inherit.

### Modified Capabilities

- `workflow-variables`: scope sources remain reference-only; `%portal` joins `%root`, `%loop`, and
  `%iteration` as reserved engine sources.

## Impact

Runtime execution context, compiled relations, compiler lowering and validation, generated
preparation, provider reservation, and workflow authoring documentation change. No new node kind,
telemetry frame, or lifecycle protocol is needed. Existing definitions keep their behavior; the new
field is opt-in and version-gated.
