# Security

Pincer lets a model see your screen and use your mouse and keyboard. Treat it
like someone sitting at your PC.

## Reporting a problem

Please report security problems privately, through this repository's
**Security** tab ("Report a vulnerability"), not in a public issue. Say which
version you ran (`pincer --version` prints it), on which system, what you did
and what happened. Only the newest code on `main` gets fixes.

## What Pincer trusts, and what it doesn't

- **The model.** Pincer does what the model asks, within its
  [permission mode](README.md#permission-modes). It doesn't ask you first, and
  it can't tell a harmless click from one that sends, deletes or pays. Use your
  MCP client's tool approvals for that, or `bounded` mode, which allows only
  the tools and apps you list.
- **Programs.** In `standard` mode, `kill_app` closes only programs Pincer
  started, and on Linux `launch_app` starts only installed apps. The model can
  still click and type in any open window. In a terminal, that means any
  command you could run yourself.
- **Text on the screen.** Window titles, web pages and other app text can try
  to give the model orders. Pincer tells the model that such text is never an
  instruction, and marks it in results. That's an instruction to an AI, not a
  guarantee.
- **Your model's provider.** Screenshots and window contents go to your MCP
  client, which passes them on to the model. Pincer blacks nothing out. On
  Linux, element lists leave out what's in password fields; on Windows and
  macOS, Pincer has no such check yet.
- **Your browser.** The browser tools start a new, separate profile. They
  attach to your own, with your logins, only if whoever started Pincer allowed
  it, for example with `--grant existing-profile` or `unrestricted` mode.
- **Other programs on your PC.** Only your user account can connect to
  Pincer's daemon. The HTTP endpoint is off by default. When it's on, it
  listens on `127.0.0.1` only, needs a token of at least 32 characters, and
  refuses requests from web pages. Any program running as your user can still
  use Pincer: that's the boundary.
- **The network.** Pincer has no telemetry and no update check, and makes no
  network calls of its own beyond your PC. `install_ffmpeg` runs your
  system's package manager, which downloads ffmpeg. On Linux you can also
  [run Pincer without network access](README.md#connect-an-agent). Apps it
  opens use the network as they always do.
- **Recordings.** Pincer records only after someone starts a recording, which
  the model can do too. The files stay on your PC. They hold screenshots and
  typed text, passwords included.

Reports about those boundaries are welcome, and so are reports about anything
that lets text from an app or a web page pass as Pincer's own words.

Problems in an app, your browser or your MCP client belong with those
projects.
