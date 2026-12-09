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

/// A file named like the GTK 3 library, mapped into this process, so that
/// `/proc/<pid>/maps` (what Pincer reads to name the toolkit) shows GTK.
struct LooksLikeGtk {
    _dir: tempfile::TempDir,
    _map: memmap2::Mmap,
}

impl LooksLikeGtk {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("scratch folder");
        let path = dir.path().join("libgtk-3.so.0");
        std::fs::write(&path, [0u8; 4096]).expect("write the stand-in library");
        let file = std::fs::File::open(&path).expect("open the stand-in library");
        // SAFETY: the file is private to this test and nothing writes to it
        // while it is mapped.
        let map = unsafe { memmap2::Mmap::map(&file) }.expect("map the stand-in library");
        Self {
            _dir: dir,
            _map: map,
        }
    }
}

/// A background click with `modifier` on a GTK or LibreOffice window has one
/// route, a synthetic press, and those toolkits drop it. So it is refused
/// before anything is sent, for that reason, whether or not the session has a
/// virtual pointer (it carries no modifier state either).
#[test]
#[ignore = "starts its own Xvfb; run inside a sandbox"]
fn a_modified_background_pixel_click_on_gtk_is_refused_before_sending() {
    const MARKER: &str = "MODIFIED_PIXEL_CLICK_ON_GTK_REFUSED";
    if in_child() {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(modified_click_on_gtk_is_refused());
        println!("{MARKER}");
        return;
    }
    let server = Server::start(XVFB_ARGS);
    let output = run_child(
        "tools::impl_::pixel_click_live_tests::a_modified_background_pixel_click_on_gtk_is_refused_before_sending",
        &server.display,
    );
    assert_child_passed(&output, MARKER);
}

async fn modified_click_on_gtk_is_refused() {
    let _gtk = LooksLikeGtk::new();
    assert!(
        synthetic_press_is_dropped(std::process::id()),
        "the test process passes for a GTK app"
    );
    let (conn, screen_num) = RustConnection::connect(None).expect("connect");
    let root = conn.setup().roots[screen_num].root;
    let window = button_window(&conn, root);
    let tool = ClickTool {
        state: ToolState::new(),
    };
    let result = tool
        .invoke(json!({
            "pid": std::process::id(),
            "window_id": window,
            "x": 50,
            "y": 60,
            "modifier": ["ctrl"],
            "delivery_mode": "background",
            (pincer_core::snapshot_store::NATIVE_WINDOW_PIXELS_ARG): true,
        }))
        .await;
    assert_eq!(result.is_error, Some(true), "{:?}", result.content);
    let structured = result.structured_content.expect("structured refusal");
    assert_eq!(structured["code"], "background_unavailable", "{structured}");
    assert_eq!(
        structured["escalation"]["recommended"], "foreground",
        "{structured}"
    );
    // The refusal gives the modifier as the reason: the session's lack of a
    // virtual pointer is not what stops this click.
    assert!(
        structured["detail"]
            .as_str()
            .is_some_and(|detail| detail.contains("modifier")),
        "{structured}"
    );

    let deadline = Instant::now() + Duration::from_millis(300);
    while Instant::now() < deadline {
        match conn.poll_for_event().expect("poll X events") {
            Some(Event::ButtonPress(press)) if press.event == window => {
                panic!("a press reached the window: {press:?}")
            }
            Some(_) => {}
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}
