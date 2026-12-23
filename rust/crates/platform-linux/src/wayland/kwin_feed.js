// Runs inside KWin while Pincer shows a drawing on a KDE Plasma Wayland
// session. It only reads: it sends the window list to the Pincer process that
// loaded it, now and after each change. Pincer unloads it with the last
// drawing, and it unloads itself once that process has left the bus.
const pincer = "@BUS_NAME@";
const script = "@SCRIPT_NAME@";

function rect(geometry) {
  return [geometry.x, geometry.y, geometry.width, geometry.height];
}

// An empty list means every desktop, or every activity.
function here(window) {
  const desktops = window.desktops;
  const activities = window.activities;
  return (
    (desktops.length === 0 ||
      desktops.some((desktop) => desktop.id === workspace.currentDesktop.id)) &&
    (activities.length === 0 || activities.includes(workspace.currentActivity))
  );
}

function send() {
  const windows = [];
  // Bottom to top.
  for (const window of workspace.stackingOrder) {
    // X11 menus, tooltips and overlays (Pincer's own among them) are unmanaged.
    if (window.deleted || !window.managed) continue;
    windows.push({
      id: String(window.internalId),
      pid: window.pid,
      title: String(window.caption),
      x11: String(window).startsWith("KWin::X11Window"),
      showing: !window.minimized && !window.hidden && here(window),
      frame: rect(window.frameGeometry),
      client: rect(window.clientGeometry),
    });
  }
  const active = workspace.activeWindow;
  const state = { active: active ? String(active.internalId) : null, windows };
  callDBus(pincer, "@PATH@", "@INTERFACE@", "Update", JSON.stringify(state));
}

// One change raises several signals; one message covers them all.
const soon = new QTimer();
soon.interval = 0;
soon.singleShot = true;
soon.timeout.connect(send);
function changed() {
  soon.start();
}

function follow(window) {
  window.frameGeometryChanged.connect(changed);
  window.stackingOrderChanged.connect(changed);
  window.minimizedChanged.connect(changed);
  window.hiddenChanged.connect(changed);
  window.desktopsChanged.connect(changed);
  window.activitiesChanged.connect(changed);
}

workspace.windowList().forEach(follow);
workspace.windowAdded.connect((window) => {
  follow(window);
  changed();
});
workspace.windowRemoved.connect(changed);
workspace.windowActivated.connect(changed);
workspace.currentDesktopChanged.connect(changed);
workspace.currentActivityChanged.connect(changed);

const alive = new QTimer();
alive.interval = 3000;
alive.timeout.connect(() => {
  const bus = "org.freedesktop.DBus";
  callDBus(bus, "/org/freedesktop/DBus", bus, "NameHasOwner", pincer, (running) => {
    if (running) return;
    alive.stop();
    callDBus("org.kde.KWin", "/Scripting", "org.kde.kwin.Scripting", "unloadScript", script);
  });
});
alive.start();

send();
