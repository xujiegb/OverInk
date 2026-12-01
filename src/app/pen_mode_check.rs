//! Main-thread integration check of the native SDL queue and the gesture bridge.
//! Synthetic packets test delivery inside OverInk, not physical pen firmware.
use super::*;

pub fn run() -> Result<(), String> {
    with_autorelease_pool(check_native_queue)
}

fn check_native_queue() -> Result<(), String> {
    let runtime = Runtime::new(false, false, false)?;
    let canvas = Window::new(&runtime, "OverInk pen test", 320, 240, true)?;
    let toolbar = Window::toolbar(&runtime)?;
    canvas.show(true)?;
    toolbar.show(true)?;
    crate::native::focus_drawing(&canvas);
    canvas.sync_and_pump_events();
    println!("Native drawing focus: {}", canvas.input_focused());
    #[cfg(target_os = "macos")]
    let monitor = crate::native::macos::PencilModeMonitor::install()?;
    #[cfg(target_os = "macos")]
    let pencil_event = Some(monitor.event_type());
    #[cfg(target_os = "windows")]
    let pencil_event = None;
    let end = register_user_event();
    if end == 0 || pencil_event == Some(end) {
        return Err("Could not reserve pen test sentinel".into());
    }
    let mut app = App::new(
        true,
        0,
        display_info()?,
        &state_dir(),
        Preferences::default(),
    );
    let presses = if cfg!(target_os = "macos") { 1 } else { 2 };
    let replay = |app: &mut App, count: u32, drawing: bool| -> Result<usize, String> {
        for _index in 0..count {
            #[cfg(target_os = "macos")]
            check(monitor.replay())?;
            #[cfg(target_os = "windows")]
            for (ty, down) in [
                (SDL_EVENT_PEN_BUTTON_DOWN, true),
                (SDL_EVENT_PEN_BUTTON_UP, false),
            ] {
                let window = if _index == 0 { canvas.id } else { toolbar.id };
                check(push_pen_button_sample(SDL_PenButtonEvent {
                    r#type: ty,
                    timestamp: 1_000_000_000
                        + u64::from(_index) * 100_000_000
                        + u64::from(!down) * 10_000_000,
                    windowID: window,
                    which: SDL_PenID(73),
                    button: 1,
                    down,
                    ..Default::default()
                }))?;
            }
        }
        check(push_user_event(end))?;
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut event = SDL_Event::default();
        let mut switches = 0;
        while Instant::now() < deadline {
            if wait_for_event(&mut event, 100) {
                let ty = event_type(&event);
                if ty.0 == end {
                    return Ok(switches);
                }
                switches += usize::from(app.pen_mode_event(
                    &event,
                    ty,
                    pencil_event,
                    drawing && !app.suspended,
                ));
            }
        }
        Err("Timed out receiving pen test events from SDL".into())
    };

    for tool in Tool::ALL {
        app.use_tool(tool);
        let expected = if tool == Tool::Pen {
            Tool::Eraser
        } else {
            Tool::Pen
        };
        if replay(&mut app, presses, true)? != 1 || app.tool != expected {
            return Err(format!("Pen mode replay failed: {tool:?} -> {expected:?}"));
        }
        println!("Pen mode: {tool:?} -> {expected:?}");
    }
    app.use_tool(Tool::Pen);
    #[cfg(target_os = "windows")]
    {
        if replay(&mut app, 1, true)? != 0 || app.tool != Tool::Pen {
            return Err("One side-button press switched tools".into());
        }
        app.use_tool(Tool::Pen);
    }
    app.use_mouse();
    if replay(&mut app, presses, true)? != 0 || !app.pass || app.tool != Tool::Pen {
        return Err("Pen gesture changed mouse passthrough mode".into());
    }
    app.use_tool(Tool::Marker);
    app.screenshot.start(&canvas, false);
    if replay(&mut app, presses, true)? != 0 || !app.screenshot.active() || app.tool != Tool::Marker
    {
        return Err("Pen gesture changed screenshot mode".into());
    }
    app.screenshot.abandon();
    if replay(&mut app, presses, false)? != 0 || app.tool != Tool::Marker {
        return Err("Pen gesture changed tool during modal input".into());
    }
    println!("Pen mode queue check passed on {}", driver());
    Ok(())
}
