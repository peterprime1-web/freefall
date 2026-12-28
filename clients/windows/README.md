# Freefall for Windows

The native desktop shell is branded **Primus**. The command-line runner and
the underlying Freefall brain remain available as separate components.

## Primus desktop shell

`primus-windows` is a chat window: a small Win32 frame in the existing Rust
Windows crate that hosts a WebView2 view of the bundled page
(`assets/chat.html`). It needs the Microsoft Edge WebView2 Runtime, which
Windows 11 includes. The page loads nothing from the network. It uses the existing Python Gemini
provider through a private JSON-lines bridge, preserving streamed text and
conversation context. Settings stores the Gemini API key in Windows Credential
Manager and stores only the selected model in `%APPDATA%\Primus\settings.ini`.
The key is masked while entered and is passed to the provider process through
stdin. Default model: `gemini-2.5-flash`. Conversations are stored in SQLite
under `%LOCALAPPDATA%\Primus`. New Chat starts a separate conversation; Stop
Generation terminates the provider process. A missing key or provider error is
shown in the conversation. The UI does not generate mock answers.

**Screen inspection.** Ask about the screen in a message or choose **Ask about
screen**. Primus displays a native Windows approval prompt that states the
primary display will be captured and sent to Gemini. Choose **Allow this
request only** or a temporary duration (5, 10, 15, 30, or 60 minutes, or the
preferred Settings duration). A temporary grant only skips later prompts for
explicit screen-inspection requests; it never captures periodically or in the
background. The grant is held in memory, expires across system sleep, is
cleared on restart, and can be revoked from Settings or the tray menu. The orb
uses a subtle green state while a grant is active. Until a duration is chosen,
no capture worker starts. The approved capture reuses
`win::capture::WinCapture`, the existing Windows.Graphics.Capture and WIC JPEG
path. The image is held in memory, sent through the private bridge to the
existing Gemini provider as multimodal input, and is not written to disk or
logged. Canceling the approval dialog captures and sends nothing. Stop or switching chats
cancels the in-flight generation and invalidates pending capture results.

**Screen authorization settings.** Settings includes the preferred duration,
the remaining time for an active grant, and an immediate revoke button. A
one-request choice does not create a temporary grant. Authorization state is
never written to settings or conversation history.

**Background activation.** A floating orb and a tray icon show that Primus is
running. `Ctrl+Shift+Space` (changeable in Settings) or a click on the orb opens
a small prompt. Right-click the orb or tray icon for Open, Ask about screen,
Settings, Show/Hide orb, Pause/Resume and Exit. Closing the main window or
choosing **Exit** quits Primus, orb and tray icon included. The shortcut and orb never capture anything:
screen questions still need an explicit request, and Primus hides its own
windows before the capture. Voice activation is not implemented.

**Open and close apps.** Send "open Spotify", "close Notepad" or "switch to Chrome".

Computer tasks can click, type, select text, scroll and use a fixed list of
keys and shortcuts (never Alt or Windows-key combinations). A task stays in one
app, including its dialogs. When it needs more steps, or a step fails or cannot
be verified, Primus looks again and asks you to approve the next plan, up to
four plans of six steps. This is done
locally, with no model call or API key. Opening uses the Start menu list;
closing is the same as clicking X, so the app can still ask to save. A name that
fits several apps is asked about.

Say "that will be all, thank you" or "okay, close Primus" to quit Primus. Only
a whole farewell counts; a bare "thank you" does not.

**Use computer.** Type a task and choose **Use computer**. Leave the list on
**Find the app for me** and name the app, or let Primus look: it matches your
words against open window titles and program names, and otherwise asks Gemini,
then reads the controls of up to three candidates. The app must be open and not
minimized. You approve the inspection, then the plan (which names the app), then
each consequential step. Terminals and system tools are never controlled. Stop
with the orb, the shortcut or the tray menu.

To configure Gemini, launch Primus, open **Settings**, enter a model name and
paste a Gemini API key, then choose **Save settings**. Leave the key field
blank to keep an existing key. **Remove API key** deletes it from Credential
Manager. Get an API key through Google AI Studio.

Build and launch it from the repository root:

```powershell
cargo build --locked --release --manifest-path clients/Cargo.toml `
  --target x86_64-pc-windows-msvc -p freefall-windows --bin primus-windows
& .\clients\target\x86_64-pc-windows-msvc\release\primus-windows.exe
```

For a checkout build, the provider bridge uses `.venv\Scripts\python.exe`.
Create the repository's Python virtual environment and install its project
dependencies before launching. The installed MSI uses its bundled Python
runtime instead.

Android remains a separate native client. The chat bridge reuses the
repository's Gemini provider and does not open a listener.

The Windows client: the shared Rust core (`../core`) plus real Windows
backends. One binary, `freefall-windows`, talks to the brain over the loopback
WebSocket like the macOS app does.

```
freefall-windows [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
                 [--mode dry-run|background|guide] [--private APP] [--seconds N]
freefall-windows --fake ...      # fake backends, any OS: nothing captured or touched
```

Dry-run is the default. Full screen is the default capture scope; `--private
APP` (the executable name, e.g. `notepad`) binds the session to the topmost
running instance of that app (pid plus process creation time). Background
mode needs `--private APP`: it only acts on the bound app, and a full-screen
session binds none. The client prints what it shares before the first
frame, and Windows draws its yellow capture border around it while the run
lasts. `--private WindowsTerminal` is refused: its tabs can hold other
programs, so the agent could see or type into the wrong one. Start a shell in
a console window of its own (`conhost.exe powershell`) and name the shell.
A Store app is found by its own executable (`Notepad`, `CalculatorApp`), not by
ApplicationFrameHost, which draws every Store app's frame:
`--private ApplicationFrameHost` is refused for that reason. When no window
matches, the error lists the visible windows it considered (title, executable
file name, and why each did not count); titles can name your files, so edit
them before sharing that list.
Esc twice stops everything.

Command results and replies go to stdout. The exit status is 0 when the task
is done, when you stopped it with Esc twice, or when there was no `--text`
(a connection check); 1 when the brain stopped the task, `--seconds` ran out
first or the run failed (no brain, for one), with the reason on stderr; 2 for bad arguments, including a blank
`--text`. The Linux client (`freefall-linux`) shares this runner.

If every build script fails on Windows with `LNK1104: cannot open file
...build_script_build-*.exe`, the checkout path is too long: files under
`clients\target` add about 130 characters, and the linker cannot open paths
over 260. Clone to a shorter path, or point Cargo at a short folder for the
session:

```powershell
$env:CARGO_TARGET_DIR = "C:\ft"
```

## Voice

Click the microphone, or turn on **Listen for the wake word** in Settings
(off by default) and say "Hey Primus". After a reply you can follow up without
the wake phrase for a few seconds. Spoken requests go through the same routes,
permissions and confirmation boxes as typed ones; confirmations are read out
but answered only by a click. "Stop" or "that's all" ends the conversation,
"close Primus" quits.

- The wake phrase is found on this computer, by the Windows speech recognizer
  (it needs a Windows speech language, for example English). Only short
  stretches of sound are examined.
- Speech to text is Gemini by default: the recording of what you say after
  waking is sent, and not stored. The Windows choice stays on this computer
  and is less accurate.
- Replies are spoken by the installed Windows voices.
- While the microphone is open the orb shows a red dot, even if the orb is
  otherwise hidden. It closes on pause, screen lock and exit.

### Manual checks

1. Start with the wake word off: no red dot, no Windows microphone icon.
2. Click the microphone, ask a question; it is shown, answered and spoken.
3. Ask a follow-up without the wake phrase, then stay quiet until standby.
4. Turn the wake word on, say "Hey Primus", pause, ask. Then in one breath.
5. Talk normally near the computer for a few minutes; count false wakes.
6. While it speaks: say "Hey Primus", press the shortcut, click Stop speaking.
7. Try a screen question and a file deletion by voice: each still needs a click.
8. Say "stop", then "close Primus".
9. Pause activation, lock Windows, exit: the microphone closes each time.
10. Unplug the chosen microphone and plug it back in.
11. Refuse microphone access in Windows privacy settings and try to talk.
12. Watch CPU and memory in Task Manager while it waits for the wake word.

## What each part does

| Part | Windows API | Decisions (tested on any OS) |
|---|---|---|
| Process identity, window list | `OpenProcess` + `GetProcessTimes` (exited processes refused), `EnumWindows`, `IsWindowVisible`, `IsIconic`, `DWMWA_CLOAKED`, `DWMWA_EXTENDED_FRAME_BOUNDS` | `winlist.rs` |
| Capture, full screen | Windows.Graphics.Capture monitor item, D3D11 staging readback, WIC JPEG | `frame.rs` (crop, fit the longer edge to 1920) |
| Capture, Private mode | one capture item per top-level window of the target, composited on black; no window or a failed window capture means no frame; `Frame.owner` is the target | `frame.rs` (composite), `winlist.rs` (paint order) |
| Accessibility | `IUIAutomation`, `ElementFromHandleBuildCache` on the target's windows, one cache request (control view, subtree) | `uia.rs` (`to_ax`, rect mapping, re-locating an element) |
| Secure fields | `IsPassword` cached; the value is never in the cache request and is read afterwards for plain fields only, never for a password field or under one; a password field is never acted on by element | `uia.rs` (`reads_value`, `plan_act`) |
| Act, background | `InvokePattern`, `TogglePattern`, `SelectionItemPattern`, `ExpandCollapsePattern`, `ValuePattern.SetValue`, `SetFocus`; raw lines as messages posted to the target's own windows (`WindowFromPoint` checked against the target; keys go to the target thread's focus window, or, when Windows reports none because the app is in the background, its caret window, active window, then topmost window). The pointer never moves. Shortcuts with modifiers need drive mode. | `uia.rs` (`plan_act`), `background.rs`, `winlist.rs` (`first_window`) |
| Act, drive | `SendInput`, every record tagged `EVENT_TAG` in `dwExtraInfo`; typed text goes one character per call with a 15 ms pause at every length (one burst lost and repeated characters in Windows 11 Notepad, and squeezing long lines down to 6 ms still corrupted 2,000-character runs, public #939); the brain refuses a Drive `type` line over 1,000 characters (about 15 s) and tells the model to split it; before each character after the first, a user key or button press, a scroll, lost hooks, a held modifier or another window in front stops the line and lets go of held keys; refused while the user holds left or right Shift, Ctrl, Alt or Win (keys the agent holds itself are left out); in Private mode every point and press must be on the target's window and keys go out only while it is in front; punctuation through `VkKeyScanExW` on the foreground layout | `keys.rs` (`drive`, `pace_typing`, `modifier_guard`, `require_on_target`) |
| Held keys and buttons | what the agent holds (`hold control`, `hold mouse`) is tracked and let go of on Esc twice, takeover, `release all`, a `SendInput` that Windows cuts short (including a character left half typed) and exit; `computer.input.nack` lists what was released | core `plan::Held`, `Input::release_all`; `keys.rs` |
| Esc twice, takeover | `WH_KEYBOARD_LL` and `WH_MOUSE_LL` on their own thread, never swallowing input; the session polls them between brain messages and before every command; if the hook loop fails (`GetMessageW` returns -1) the session stops as if Esc was pressed twice | `hooks.rs`, core `safety.rs`, `session.rs` (`poll_user`) |

Esc twice stops the session in every mode. Takeover (user input interrupting
the agent) applies while commands run or the agent holds a key or button,
and not in background or guide mode, as in the macOS app: the rest of the
batch never runs and held keys are let go.

Esc twice may not reach Freefall while a window running as administrator
has focus: Windows does not pass input meant for an elevated window to a
non-elevated process's hooks. Click a normal window first, or close the
terminal running `freefall-windows`. The client says so before the first frame.

Drive mode needs a consent UI the headless binary does not have, so
`freefall-windows` refuses `--mode drive` today (TODO in
`clients/core/src/runner.rs`). The drive fixes above are tested with fakes on
any OS and, on the Windows runner, by `tests/e2e_windows.rs`; none has run on
a real desktop yet.

The session sends `platform: "windows"` in `session.create`, so the brain plans
ctrl shortcuts (`cmd` is the Windows key there), the safety gate confirms
Shift+Delete and checks other combos for risk, and typed text goes through
the Windows shell deny rules.

Coordinates: the client is per-monitor DPI aware (v2), so global points are
physical pixels and every display reports scale 1. Full-screen capture uses
the primary monitor (display 1). At startup, `--private APP` picks the monitor
showing the largest part of the app's topmost visible window. It stays on
that monitor for the session. If you move the app to another monitor, start
a new session there.

## Tests

```
make test-windows      # every decision above, on any OS
make check-windows     # the real backends type-check for x86_64-pc-windows-msvc, warnings denied
make test-clients      # plus the real brain: tests/brain_platform.rs checks ctrl is planned for this client
```

`tests/e2e_windows.rs` runs on a real Windows desktop only (the
`windows-latest` CI job sets `FREEFALL_WINDOWS_E2E=1`): it starts the brain
with a scripted fake model and the fixture app (`src/bin/fixture.rs`: a Name
field, a Password field holding a known secret, a button), binds to the
fixture in Private mode, types into the field and presses the button through
UI Automation, and checks that the fixture saw the press, the secret never
appeared in any tree, every read and frame was the fixture's, a full-screen
frame is a JPEG of the primary display, and the hooks turn the user's Esc
twice into a stop while ignoring the agent's own tagged Esc.

## Windows CI coverage

The [CI workflow](../../.github/workflows/ci.yml) runs Clippy and the Rust
client tests on a Windows runner, then the desktop end-to-end tests against
the fixture app: capture, UI Automation and the hooks. The separate `msi` job
builds the installer, then installs, checks and removes it.

Try the release on your own setup and report differences, especially for
particular apps, Windows versions and display configurations.

## Packaging

`packaging/build-msi.ps1` builds `Freefall-<version>-x64.msi` (WiX 5, pinned):
the release client in `bin\` (added to PATH), the python.org Windows
embeddable Python in `brain\python\` (version and SHA-256 pinned in the
script), the brain and its dependencies next to it, `freefall-brain.cmd`
to start it on loopback, and `freefall.cmd`, the Start menu entry. Only
`bin\` goes on PATH, so `bin\freefall-brain.cmd` runs the brain launcher one
folder up: `freefall-brain.cmd` (arguments pass through, e.g. `--port 8799`)
and `freefall-windows` both work by name in a new terminal (public #1105).

- **Started by hand.** `freefall-windows` run from a terminal, without
  `--fake`, starts the bundled brain itself when nothing listens at `--brain`
  (public #1213: it used to stop at "connection refused"). It finds the brain
  one folder above its own `bin\` (`brain\python\python.exe`), runs it the
  way `freefall-brain.cmd` does on the `--brain` port, waits up to a minute
  for it to listen, prints its notes (a missing model key, for one), and
  stops it when the run ends; the brain also exits when the client's pipe to
  it closes. If the brain exits before it listens, never listens, or dies
  during the run, the error ends with the brain's own output, one `brain:`
  line each. `--fake` never starts one (it is the Start menu entry's check),
  and a client outside an install adds how to start a brain to "cannot reach
  the brain".

- **The brain proves it is ours.** A brain the client or the Start menu entry
  starts gets a fresh 32-byte owner token in `FREEFALL_OWNER_TOKEN` (the
  entry makes it with the bundled Python). Every client run sends a fresh
  nonce and HMAC-SHA256(token, "freefall owner app\n" + nonce) in
  `session.create` and needs HMAC-SHA256(token, "freefall owner brain\n" +
  nonce) back in `session.created`: the Mac app's handshake. Until then the
  client acts on nothing the brain sends (no command, element table or
  confirmation reply), and without it the run stops with "brain not
  verified" before any frame. The token never crosses the socket. If another
  program (not a Freefall brain) holds the asked port, the client starts its
  brain on the next free one, up to 10 ports on. A brain started by hand
  (`freefall-brain.cmd`, no token) is used as it is, and the run prints
  "brain not verified: this launch did not start the brain".

- **A second launch.** A brain started with a token serves only the
  Freefall that started it. A second Start menu launch, or
  `freefall-windows` in a terminal, while that brain runs is refused by
  it: the client says "another Freefall is running ... Close that Freefall
  first (on Windows, the "Freefall brain" window on the taskbar)" and exits
  3, and the Start menu entry prints "Freefall is already running" at once
  instead of waiting a minute for a second brain that cannot get the port.
  If the first launch's brain window was closed, `freefall-windows` starts
  its own brain with a fresh token.

- **Keys and hosted services.** The brain the client or the Start menu entry
  starts keeps the keys set in the shell (that is where the planner's key
  lives on Windows), but runs with `serve --only-named-hosted`: the safety
  check and speech-to-text use a hosted model only when you named one
  (`decider` / `stt` in the brain's config file, `FREEFALL_DECIDER` /
  `FREEFALL_STT`, or `--decider` / `--stt` to `freefall-brain.cmd`).
  Otherwise the safety check is the offline `local` checker and push to talk
  is off, even with `OPENAI_API_KEY` set, and the brain prints a `note:`
  saying so (public #1250). Every run then prints which hosted services the
  brain sends the screen, text or audio to, from its `session.created`, for
  example `hosted services the brain sends screen, text or audio to:
  Anthropic (planner)`. A self-hosted server is named when its
  `FREEFALL_<VENDOR>_BASE_URL` in this shell is not loopback; an
  OpenAI-compatible server without one is named as "set in the brain's
  config". `freefall-brain.cmd` run by hand does not add the flag.

- **What a user sees.** The installer shows the license, its progress and a
  last page that says where Freefall was installed and that it is in the
  Start menu (WiX's UI extension, pinned to the WiX version). The Start menu
  entry "Freefall" (all users) runs `freefall.cmd`. It first says that the
  Windows preview plans each task and shows what it would do, and does not
  click or type yet. It starts the brain in its own minimized window through
  `freefall-brain.cmd`, unless a brain already answers. It waits up to a
  minute for the connection check to pass (`freefall-windows --fake` with no
  task: fake backends, so the check installs no input hooks and captures no
  screen), then asks for tasks and runs each one with `freefall-windows` in
  dry-run. `cmd.exe` runs both launchers, so no new program ships for them;
  the build writes them with CRLF line ends. Apps and features lists Freefall
  with links to the project and its issues, and removes it.
- **Package check.** Before installing anything, the `msi` CI job and the
  release job run `scripts/ci/check_msi.py tables` on the built MSI. It reads
  the MSI's own database and fails unless it ships `freefall.cmd`, both
  `freefall-brain.cmd` copies, the client, the brain's `python.exe` and
  `LICENSE.txt`, the Start menu entry running `freefall.cmd`, the PATH entry,
  the setup pages and the upgrade code. The v0.2.0 MSI had no launchers, no
  Start menu entry and no setup pages (public #1440, #1462). The same script
  runs locally with msitools: `python3 scripts/ci/check_msi.py tables <msi>`.
- **No Visual C++ runtime needed.** The client links the C runtime in
  (`+crt-static`): a clean Windows has no Visual C++ runtime, and the
  v0.2.0 client needed `VCRUNTIME140.dll`. The CI runners have that runtime,
  so the build checks the client's imports (`check_msi.py imports`) instead.
- **Install check.** The `msi` CI job and the release job run
  `packaging/check-msi.ps1` on the runner after the build. It installs the
  MSI silently and checks the Apps and features entry (name, version,
  publisher, uninstall command), the Start menu entry and its target, the
  installed files, that the installed brain imports, and, with the PATH a
  new terminal gets, that `freefall-brain.cmd` and `freefall-windows` are
  found by name and the brain starts by name. Then it uninstalls
  and checks that the entry, the Start menu entry and the folder are gone.

- **Signed Python.** Windows Smart App Control, which runs only signed or
  reputable code, blocked the unsigned `_asyncio.pyd` and `_overlapped.pyd` of
  the earlier standalone CPython, so the brain could not start (public #810).
  python.org's embeddable Python is signed, and the build fails unless every
  `.exe`, `.dll` and `.pyd` in it has a valid signature from an exact,
  expected signer, matched by certificate thumbprint and common name: the
  Python Software Foundation for everything except `vcruntime140.dll` and
  `vcruntime140_1.dll`, which are Microsoft's: their own signature ("Microsoft
  Windows Software Compatibility Publisher"), or the Windows system catalog's
  ("Microsoft Windows"), which Windows can report instead because it ships the
  same DLLs. The SHA-256 pin on the archive fixes the files themselves. A
  failed check lists every file that did not match.
- **Hash-locked dependencies,** as the macOS DMG does: every dependency is an
  exact pin in `pyproject.toml` (with `pywin32`, mcp's Windows-only
  dependency, under a `sys_platform == 'win32'` marker), installed from
  `scripts/brain-lock-windows.txt` (`python3 scripts/dmg_brain.py lock`
  regenerates it with `uv pip compile --python-platform x86_64-pc-windows-msvc
  --generate-hashes`) with `--require-hashes --no-deps`, wheels only, from
  PyPI only, with `PIP_CONFIG_FILE` set to the null device and no `PIP_*`
  variable from the build machine. The build fails if the lock and the pins
  differ or if pip installed anything that is not an exact pin. The embeddable
  Python has no pip, so a host Python of the same minor version installs into
  its `Lib\site-packages` through a throwaway build venv, and the brain itself
  is built offline (`--no-build-isolation --no-index`) with the locked
  setuptools.
- **Only what the brain runs,** as the macOS DMG does (`PRUNE_SITE` in
  `scripts/dmg_brain.py`). setuptools is left out after the build: its
  unsigned launchers would ship, and its `distutils-precedence.pth` would run
  at every brain start. Of pywin32 only what mcp imports stays: `pywintypes`,
  `win32api`, `win32con` and `win32job` (with `_win32sysloader` and the
  pywintypes DLL). Pythonwin, COM, ISAPI, the service host, the demos, tests,
  headers and the other extension modules are left out. The build, and the
  install check on the installed copy, import these modules and fail if they
  do not load.
- **Still unsigned:** the client and the compiled parts of some dependency
  wheels (cffi, cryptography, msgpack, pillow, pydantic-core, pywin32,
  rpds-py, websockets). The build prints them; Smart App Control judges those
  by reputation.
- **Isolated brain:** `freefall-brain.cmd` runs `python.exe -I -B`, so user
  site-packages, `PYTHONPATH` and `PYTHONUSERBASE` cannot load code into it.
- **No build-machine paths:** the client is built with `--remap-path-prefix`
  for the checkout and the cargo home, pip installs with `--no-compile`,
  `direct_url.json` and the console-script launchers are removed, byte-code is
  compiled once with
  `python -B -m compileall -f -s <stage> -p brain\python --invalidation-mode unchecked-hash`,
  and the build fails if any staged file still names the checkout, the stage
  folder or the cargo home.

It builds a file; it does not sign, upload or publish. The `msi` CI job runs it
on every pull request, with Python 3.13 as the host.

```
pwsh clients/windows/packaging/build-msi.ps1 -HostPython python
```

## Files

Press **Folders** and add the folders Primus may use. Whole drives, your user
folder and system folders are refused. Then ask in the chat, for example "find
the PDF I downloaded yesterday", "summarise my biology notes", "find duplicate
files", "organise these files by year and type", "create a spreadsheet of these
expenses" or "undo the last file change".

- Reads PDF, DOCX, PPTX, XLSX, CSV, text, Markdown and code. Pictures and
  scanned PDFs (first 20 pages) are read with Windows' own text recognition, on
  this computer. Searching inside files does not include them.
- Creates TXT, Markdown, DOCX, XLSX, PPTX, CSV and PDF. A changed version of a
  document is a new file; the original's formatting is not carried over.
- Nothing is overwritten. Moving, renaming, copying and deleting ask first.
  Deleting means the Recycle Bin, and you restore from there.
- To answer, Gemini receives file names and the relevant excerpts. Answers are
  kept in chat history, so later messages in that chat send them again.

## Playing files, pop-ups and longer tasks

- "Play me a video", "play the song X", "play the next one", "open my X folder": files are looked for only in the folders you added. Only videos, music, pictures, documents and folders are opened, never programs, scripts or shortcuts.
- Pop-ups: after Primus opens an app it presses only Not now, No thanks, Later, Skip, Dismiss, Close, Got it or Cancel inside a dialog. It never presses Accept, OK, Sign in, Buy or anything on a save or delete question. Say "close the popup" at other times. Turn it off in Settings.
- Apps you open yourself are not watched.

Check on a real Windows PC: open Word through Primus with a pop-up due; "open Word and write a short letter"; a task with several dialogs; "play me a video file" with a Videos folder added.

"Use computer" is no longer needed for requests that name an app ("write a short letter in Word") or point at the screen ("click Save"). The approvals are unchanged, and the button stays for anything Primus does not recognise.

## Web search

Chat replies can use Gemini's Google Search tool, with no browser opened; sources are listed under the answer. It is not used for screen captures, computer plans or file requests. Turn it off with "Search the web when answering" in Settings. Google may limit or charge for search on your API key. Google's terms require its Search Suggestions widget, which Primus does not yet render (it links the queries instead): sort that out before giving Primus to others.

## Task Manager

Tasks run on their own thread, one at a time, while the chat stays usable. Add
one in the **Tasks** panel (sidebar, or **Task Manager** in the tray and orb
menu), or say or type "task: ...", "in the background, ..." or "remind me to
... at 5pm".

- A task is planned by Gemini into typed steps: `think`, `search`, `save` (a new
  file in Documents\Primus, never replacing one), `files` (the file assistant,
  in the allowed folders only, with its own confirmations), `open` and `control`
  (computer control; both ask first) and `more`, which adds further steps after
  reading results. Added steps can only think, search and save, so text read
  from a page or file cannot make a task touch files or apps. Nothing runs
  commands.
- App control uses the same flow and kill switch as the chat. Every plan is
  shown for approval, even while a timed computer approval is running.
- **Schedules:** "in 20 minutes", "at 17:00", "tomorrow at 8am", "every day at
  7:00", or the Run at box. Tasks run only while Primus is open. After a
  restart, future ones stand; missed ones wait for **Allow**. Cancelling a daily
  task ends the series.
- Finished and failed tasks raise a Windows notification and are written into
  the current chat.
- States: pending, running, completed, failed, cancelled. History is kept in
  `%LOCALAPPDATA%\Primus\tasks.sqlite3`. **Remove** hides a finished task; it
  does not erase it from that file.
- After a restart, a task that was running is failed and never resumed; one that
  was waiting its turn is held until you choose **Allow**. Approvals are not saved.
- Each model call stops after three minutes, or at once when the task is cancelled.

Code: `src/tasks/` (model, store, planner, schedule, manager), `src/task_host.rs`
and the task section of `src/shell.rs`. A new kind of step is an `Action` with
its approval rule and a `Tools` method.

### Autonomous agent

A task is an objective. Gemini plans it with the tools in
`src/tasks/tools.rs` (only those available right now are offered), Primus
carries the steps out, shows each result to the next, replans a failed step
(twice at most), and after anything that changed something or failed, asks
Gemini whether the objective was met. An unmet objective is reported as failed.
An unclear one gets a question to answer in the Tasks panel. Start one there,
or with "agent: ...", "goal: ..." or "task: ...".

| Tool | Approval |
| --- | --- |
| think, search, save, list, grep, read | none (read tools see allowed folders only) |
| edit | each time, showing the exact text removed and added; the old file is kept in `%LOCALAPPDATA%\Primus\agent-backups` |
| test | each time, showing the command |
| screen | each time, or a running timed screen approval when your own words mention the screen |
| open, control | each time |
| files | the file assistant's own confirmations |

Tests are only `cargo test`, `npm test`, `go test ./...`, `python -m pytest -q`
or `dotnet test`, chosen from the project's files. They run the project's own
code with your account's rights and are not sandboxed, so only allow them for
code you trust. Build and script files are never edited. Steps added after
planning cannot open or control apps, look at the screen, or search the web once
files have been read. A task stops after 30 Gemini requests or 24 steps.
Pause takes effect after the current step. A failed or cancelled task can be
resumed with its finished steps kept; approvals are asked again.

## Talking from the floating button

The orb has a microphone button at its lower right: it opens the floating window
and starts listening, and pressed again it stops. The floating window has the
same button, and shows what was heard and the reply.
