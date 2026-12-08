use std::{
    thread,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager, WebviewWindow};

#[tauri::command]
pub fn native_smoke_report(message: String) {
    eprintln!("Native UI smoke: {message}");
}

fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(16);
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        thread::sleep(Duration::from_millis(200));
    }
    false
}

fn visible(app: &AppHandle, label: &str) -> bool {
    app.get_webview_window(label)
        .is_some_and(|window| window.is_visible().unwrap_or(false))
}

fn click(window: &WebviewWindow, stage: &str, selector: &str) {
    let stage = serde_json::to_string(stage).unwrap();
    let selector = serde_json::to_string(selector).unwrap();
    let script = format!(
        r#"
        (() => {{
          const stages = window.metrikSmokeStages ??= new Set();
          if (stages.has({stage})) return;
          const diagnostics = window.metrikSmokeDiagnostics ??= {{}};
          const log = (reason) => {{
            if (diagnostics[{stage}] === reason) return;
            diagnostics[{stage}] = reason;
            const shell = document.querySelector('.strip-shell');
            window.__TAURI_INTERNALS__.invoke('native_smoke_report', {{message: `${{{stage}}}: ${{reason}}; viewport ${{innerWidth}}x${{innerHeight}}; ${{shell?.className ?? ''}}`}});
          }};
          const button = document.querySelector({selector});
          if (!button || button.disabled || button.closest('[inert]')) return log('not available yet');
          if (getComputedStyle(button).opacity !== '1') return log('button is hidden');
          if (button.matches('[aria-expanded="false"]') && document.querySelector('.strip-button--expand')) return log('main panel button is exposed while collapsed');
          const bounds = button.getBoundingClientRect();
          if (bounds.left < 0 || bounds.top < 0 || bounds.right > innerWidth || bounds.bottom > innerHeight) return log(`clipped at ${{JSON.stringify(bounds)}}`);
          const midX = bounds.left + bounds.width / 2;
          const midY = bounds.top + bounds.height / 2;
          const hits = [[midX, midY], [bounds.left + 2, midY], [bounds.right - 2, midY], [midX, bounds.top + 2], [midX, bounds.bottom - 2]];
          if (!hits.every(([x,y]) => button.contains(document.elementFromPoint(x,y)))) return log('hit area partially covered');
          stages.add({stage});
          log('clicked');
          button.click();
        }})();
    "#
    );
    let _ = window.eval(script);
}

fn check_open(app: &AppHandle, label: &str, stage: &str, selector: &str) -> Result<(), String> {
    let window = app
        .get_webview_window(label)
        .ok_or_else(|| format!("missing {label}"))?;
    if !wait_for(|| {
        click(&window, stage, selector);
        visible(app, "expanded")
    }) {
        return Err(format!("{stage}: no visible expanded window"));
    }
    eprintln!("{stage}: a hit-testable shortcut opened the native main panel");
    Ok(())
}

fn run(app: &AppHandle) -> Result<(), String> {
    crate::set_surface_visible_inner(app, "compact", true, None)?;
    if !wait_for(|| visible(app, "main")) {
        return Err("compact window did not become visible".to_string());
    }
    check_open(
        app,
        "main",
        "compact card",
        ".widget-titlebar .widget-expand",
    )?;

    crate::set_surface_visible_inner(app, "expanded", false, None)?;
    crate::set_surface_visible_inner(app, "strip", true, None)?;
    if !wait_for(|| visible(app, "strip")) {
        return Err("strip did not become visible".to_string());
    }
    let strip = app.get_webview_window("strip").ok_or("missing strip")?;
    let horizontal_menu = ".strip-shell--horizontal .strip-button--menu[aria-expanded='false']";
    if !wait_for(|| {
        click(&strip, "horizontal menu", horizontal_menu);
        click(
            &strip,
            "horizontal strip",
            ".strip-shell--horizontal .strip-button--expand",
        );
        visible(app, "expanded")
    }) {
        return Err("horizontal strip: no visible expanded window".to_string());
    }
    if !visible(app, "main") || !visible(app, "strip") {
        return Err("opening the main panel hid a floating surface".to_string());
    }
    eprintln!("horizontal strip: menu opened and the shortcut opened the native main panel");

    crate::set_surface_visible_inner(app, "expanded", false, None)?;
    if !wait_for(|| {
        click(&strip, "horizontal menu reopened", horizontal_menu);
        click(&strip, "orientation", ".strip-shell--horizontal .strip-controls [title='Switch to vertical'], .strip-shell--horizontal .strip-controls [title='切换为竖条']");
        click(
            &strip,
            "vertical menu",
            ".strip-shell--vertical .strip-button--menu[aria-expanded='false']",
        );
        click(
            &strip,
            "vertical strip",
            ".strip-shell--vertical .strip-button--expand",
        );
        visible(app, "expanded")
    }) {
        return Err("vertical strip: no visible expanded window".to_string());
    }
    if !visible(app, "main") || !visible(app, "strip") {
        return Err("opening the main panel hid a floating surface".to_string());
    }
    eprintln!("vertical strip: the shortcut opened the native main panel");
    Ok(())
}

pub fn start(app: AppHandle) {
    thread::spawn(move || match run(&app) {
        Ok(()) => app.exit(0),
        Err(error) => {
            eprintln!("Native UI smoke failed: {error}");
            app.exit(1);
        }
    });
}
