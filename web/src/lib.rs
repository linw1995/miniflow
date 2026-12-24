#![cfg(all(target_arch = "wasm32", target_os = "unknown"))]

mod client;
mod history;
mod markdown;
mod selection;
mod view;

use client::Workbench;
use ely_gpui_component::{
    Assets,
    theme::{Mode, Theme},
};
use gpui::{AppContext, Application, KeyBinding, WindowOptions, actions};
use gpui_web::{CanvasFontFallback, WebBackendPreference, WebPlatform};
use std::rc::Rc;
use wasm_bindgen::prelude::*;

actions!(
    mf_web,
    [
        LineBreak,
        Submit,
        Steer,
        WithdrawNext,
        WithdrawSteering,
        CancelTurn,
        Commands,
        NewChat,
        Sessions,
        Browse,
        Edit,
        CopySelection,
        ClearSelection
    ]
);

#[wasm_bindgen(start)]
pub fn start() {
    gpui_platform::web_init();
    let platform = Rc::new(WebPlatform::new_with_backend_and_font_fallback(
        false,
        WebBackendPreference::Auto,
        CanvasFontFallback::EmojiAndCjk,
    ));
    Application::with_platform(platform)
        .with_assets(Assets)
        .run(|cx| {
            ely_gpui_component::init(cx).expect("initialize Ely fonts, icons and key bindings");
            Theme::set_mode_now(Mode::Light, cx);
            cx.bind_keys([
                // PromptInput captures Ely's Enter action. Override the binding only in this editor.
                KeyBinding::new("enter", LineBreak, Some("MfEditor > ElyInput")),
                KeyBinding::new("alt-enter", Submit, Some("MfEditor > ElyInput")),
                KeyBinding::new("alt-s", Steer, Some("MfEditor > ElyInput")),
                KeyBinding::new("alt-up", WithdrawNext, Some("MfEditor > ElyInput")),
                KeyBinding::new("alt-down", WithdrawSteering, Some("MfEditor > ElyInput")),
                KeyBinding::new("escape", Browse, Some("MfEditor > ElyInput")),
                KeyBinding::new("escape", ClearSelection, Some("MfBrowse")),
                KeyBinding::new("cmd-c", CopySelection, Some("MfBrowse")),
                KeyBinding::new("ctrl-c", CopySelection, Some("MfBrowse")),
                KeyBinding::new("i", Edit, Some("MfBrowse")),
                KeyBinding::new("ctrl-c", CancelTurn, Some("MfRunning")),
                KeyBinding::new("ctrl-c", CancelTurn, Some("MfRunning > ElyInput")),
                KeyBinding::new("ctrl-p", Commands, Some("MfWorkbench")),
                KeyBinding::new("ctrl-n", NewChat, Some("MfWorkbench")),
                KeyBinding::new("ctrl-s", Sessions, Some("MfWorkbench")),
            ]);
            cx.open_window(WindowOptions::default(), |window, cx| {
                cx.new(|cx| Workbench::new(window, cx))
            })
            .expect("open chat window");
            cx.activate(true);
        });
}
