#![forbid(unsafe_code)]

use super::*;

const TITLE: &str = "OverInk native pen CI";

pub(crate) fn run() -> Result<(), String> {
    let runtime = Runtime::new(false, false, false)?;
    let window = Window::new(&runtime, TITLE, 480, 320, true)?;
    let renderer = Renderer::new(&window, true)?;
    window.set_geometry(64, 64, 480, 320)?;
    window.set_always_on_top(true);
    window.show(true)?;
    renderer.clear([1.; 4])?;
    renderer.present()?;
    window.raise();
    window.sync_and_pump_events();
    while poll_event(&mut SDL_Event::default()) {}

    let state = tempfile::tempdir().map_err(|error| error.to_string())?;
    let mut app = App::new(false, 0, Vec::new(), state.path(), Preferences::default());
    #[cfg(target_os = "macos")]
    {
        let monitor = crate::native::macos::PencilModeMonitor::install()?;
        exercise(&mut app, &window, |app| {
            if !crate::native::macos::overink_ci_post_pencil() {
                return Err("AppKit could not post the test event".into());
            }
            let event = receive(|_, ty| monitor.matches(ty))?;
            let switched = app.pen_mode_event(&event, true, monitor.matches(event_type(&event)));
            let mut event = SDL_Event::default();
            while wait_for_event(&mut event, 40) {
                if monitor.matches(event_type(&event)) {
                    return Err("One AppKit gesture queued multiple SDL events".into());
                }
            }
            Ok(switched)
        })
    }
    #[cfg(target_os = "windows")]
    {
        let path = std::env::var_os("OVERINK_CI_PEN_INJECTOR").ok_or("Missing pen injector")?;
        let mut child = std::process::Command::new(path)
            .stdin(std::process::Stdio::piped())
            .spawn()
            .map_err(|error| error.to_string())?;
        let result = (|| {
            use std::io::Write;
            let mut input = child.stdin.take().ok_or("Missing injector stdin")?;
            let mut send = |command| {
                input
                    .write_all(&[command])
                    .map_err(|error| error.to_string())
            };
            send(b'h')?;
            receive(|event, ty| {
                matches!(ty, SDL_EVENT_PEN_PROXIMITY_IN | SDL_EVENT_PEN_MOTION)
                    && event_window(event, ty) == Some(window.id)
            })?;
            exercise(&mut app, &window, |app| {
                let mut switched = false;
                for (index, command) in b"dudu".iter().copied().enumerate() {
                    send(command)?;
                    let down = command == b'd';
                    let event = receive(|event, _| {
                        pen_button_event(event).is_some_and(|button| {
                            button.windowID == window.id
                                && button.button == 1
                                && button.down == down
                        })
                    })?;
                    let changed = app.pen_mode_event(&event, true, false);
                    if index == 2 {
                        switched = changed;
                    } else if changed {
                        return Err("A single side-button press or release switched tools".into());
                    }
                }
                Ok(switched)
            })?;
            send(b'q')
        })();
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().map_err(|error| error.to_string())?;
        result?;
        if !status.success() {
            return Err(format!("Windows pen injector exited with {status}"));
        }
        Ok(())
    }
}

fn exercise(
    app: &mut App,
    window: &Window,
    mut gesture: impl FnMut(&mut App) -> Result<bool, String>,
) -> Result<(), String> {
    for tool in Tool::ALL {
        app.use_tool(tool);
        let expected = if tool == Tool::Pen {
            Tool::Eraser
        } else {
            Tool::Pen
        };
        assert!(gesture(app)?, "{tool:?} did not switch tools");
        assert_eq!(app.tool, expected);
        println!("{tool:?} -> {expected:?}");
    }
    app.use_tool(Tool::Marker);
    app.use_mouse();
    assert!(!gesture(app)? && app.pass && app.tool == Tool::Marker);
    println!("Mouse mode ignored the gesture");
    app.use_tool(Tool::Marker);
    app.screenshot.start(window, false);
    assert!(!gesture(app)? && app.screenshot.active() && app.tool == Tool::Marker);
    println!("Screenshot mode ignored the gesture");
    Ok(())
}

fn receive(matches: impl Fn(&SDL_Event, SDL_EventType) -> bool) -> Result<SDL_Event, String> {
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut event = SDL_Event::default();
    while Instant::now() < deadline {
        if wait_for_event(&mut event, 50) && matches(&event, event_type(&event)) {
            return Ok(event);
        }
    }
    Err("Timed out waiting for a native pen event in the SDL queue".into())
}
