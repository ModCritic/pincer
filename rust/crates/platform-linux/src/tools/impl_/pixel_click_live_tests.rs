//! Live checks of click's X11 pixel route on a private Xvfb. The test body
//! runs in a child copy of the test binary with `DISPLAY` set to that server
//! (see `crate::input::xlib_live_tests`).

use super::*;
use crate::input::xlib_live_tests::{assert_child_passed, in_child, run_child, Server, XVFB_ARGS};
use pincer_core::action_record::{ActionExecutionRecord, ActionRoute, ActionTransport};
use std::time::{Duration, Instant};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    ButtonPressEvent, ConnectionExt as _, CreateWindowAux, EventMask, KeyButMask, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

/// A mapped 200x200 window at (10, 10) that selects button events.
fn button_window(conn: &RustConnection, root: u32) -> u32 {
    let window = conn.generate_id().expect("window id");
    conn.create_window(
        0,
        window,
        root,
        10,
        10,
        200,
        200,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new().event_mask(EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE),
    )
    .expect("CreateWindow");
    conn.map_window(window).expect("MapWindow");
    conn.get_input_focus()
        .expect("sync request")
        .reply()
        .expect("sync");
    window
}

/// The first button press on `window` within two seconds.
fn first_press(conn: &RustConnection, window: u32) -> ButtonPressEvent {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match conn.poll_for_event().expect("poll X events") {
            Some(Event::ButtonPress(press)) if press.event == window => return press,
            Some(_) => {}
            None if Instant::now() >= deadline => panic!("no button press reached the window"),
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

/// A background pixel click with `modifier` reaches the window as a
/// synthetic XSendEvent press (the AT-SPI and virtual-pointer routes take no
/// modifier state), so its result must say so: the action record names the
/// XSendEvent transport and the `synthetic_events` route, never XTest and
/// `global_input`.
#[test]
#[ignore = "starts its own Xvfb; run inside a sandbox"]
fn a_modified_background_pixel_click_reports_synthetic_events() {
    const MARKER: &str = "MODIFIED_PIXEL_CLICK_REPORTS_SYNTHETIC_EVENTS";
    if in_child() {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(modified_click_reports_synthetic_events());
        println!("{MARKER}");
        return;
    }
    let server = Server::start(XVFB_ARGS);
    let output = run_child(
        "tools::impl_::pixel_click_live_tests::a_modified_background_pixel_click_reports_synthetic_events",
        &server.display,
    );
    assert_child_passed(&output, MARKER);
}

async fn modified_click_reports_synthetic_events() {
    let (conn, screen_num) = RustConnection::connect(None).expect("connect");
    let root = conn.setup().roots[screen_num].root;
    let window = button_window(&conn, root);
    let tool = ClickTool {
        state: ToolState::new(),
    };
    let args = json!({
        "pid": std::process::id(),
        "window_id": window,
        "x": 50,
        "y": 60,
        "modifier": ["ctrl"],
        "delivery_mode": "background",
        (pincer_core::snapshot_store::NATIVE_WINDOW_PIXELS_ARG): true,
    });
    let result = tool.invoke(args.clone()).await;
    assert_ne!(result.is_error, Some(true), "{:?}", result.content);

    let press = first_press(&conn, window);
    assert_ne!(
        press.response_type & 0x80,
        0,
        "the press is a synthetic event"
    );
    assert!(
        press.state.contains(KeyButMask::CONTROL),
        "the press carries Ctrl"
    );
    assert_eq!((press.event_x, press.event_y), (50, 60));

    let structured = result.structured_content.expect("structured result");
    let record = ActionExecutionRecord::from_legacy("click", &args, &structured)
        .expect("the click result normalizes to an action record");
    assert_eq!(
        record.transport,
        ActionTransport::LinuxXSendEvent,
        "{structured}"
    );
    assert_eq!(
        record.transport.route(),
        ActionRoute::SyntheticEvents,
        "{structured}"
    );
}
