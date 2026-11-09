# AGENTS.md

Rust project (`vanguard_os`, edition 2021): an egui/eframe "fake OS" with a boot animation, a
desktop, and a terminal that handles slash-commands, calls a remote LLM, and writes/executes
generated scripts. It is a port of a Python prototype — `Cargo.toml` comments name the Python
module each dependency replaces. Comments and log strings are Russian/English mixed; keep that
style.

**Two binaries + one lib** (since Stage 2, 2026-10-13). The engine is a separate process from
the GUI:

- `vanguard_os` (default for `cargo run`) — the **shell**: egui render, AI stream to Ollama,
  and an IPC *client*. Entry `src/main.rs`.
- `vanguard_core` — the **core**: TCP server on `127.0.0.1:7331` doing the heavy/system work
  (slash-commands, `/run`, `rustc -O` compilation, telemetry). Entry `src/bin/core.rs`. The
  shell **autostarts it on demand** (see `ipc_client.rs`), so `cargo run` alone is enough —
  and it does that by re-launching **its own exe** with `--core`, no longer by finding
  `vanguard_core.exe` beside it. That is what makes the distribution one file (`vg dist`).
- `vanguard_os_lib` (`src/lib.rs`) — shared code: the IPC protocol, `ai_core`, and the engine
  moved to `src/core/{shell,executor,telemetry}.rs`. Both binaries are thin wrappers over it,
  which is what keeps the protocol from drifting apart.

The split exists for one measured reason: `rustc -O` compilation used to run on the UI thread
and froze the render for seconds. Everything else stayed in the shell because it is not heavy
(AI streaming is SSE on a background thread already).

**How one binary serves both roles.** `src/main.rs` pulls the core entry in as
`#[path = "bin/core.rs"] mod core_server;` and runs `core_server::main()` when `--core` is on the
command line. The `fn main` in `bin/core.rs` is therefore `pub(crate)`, not private — a parent
module cannot see a private child item (E0603, hit on the first attempt) and not `pub` either,
since nothing outside the crate should call it. The two-process runtime split above is untouched;
only the *file layout* changed, and `vanguard_core.exe` still exists for `vg core` and for
`fs_smoke.ps1`. Cost: the shared file now compiles into both binaries — the shell went 8.77 →
8.95 MB (dynamic) purely from carrying the core's body.

## Commands

- `. "$env:TEMP\opencode\psinit.ps1"` — **put this at the top of every shell call.** One line that
  dot-sources the tracked `tools/psinit.ps1` through a throwaway stub in `%TEMP%`, and buys:
  UTF-8 for the console **and** for `$OutputEncoding` (otherwise `Пользователь` comes back as
  mojibake, and any Russian text sent to a native command down a pipeline becomes `?`),
  `%TEMP%` expanded out of its 8.3 short form, `Set-Location` into the repo, and the shortcuts
  `vg check|build|smoke|run|core|kill|all`, `vgkill`, `gst`, `glg [n]`, `q`.
  - **To run a snippet under PowerShell 7, wrap it in `q`** — never call
    `pwsh -Command '<text>'` directly. The outer shell is PS 5.1, which does not escape embedded
    double quotes when it builds a native command line, so `pwsh -Command 'Write-Output ("x"+1)'`
    arrives as `Write-Output (x+1)` and dies with *"x is not recognized"*. `q` base64-encodes the
    snippet (`-EncodedCommand`) — no quoting layer at all, and Cyrillic survives byte-exact:
    ```powershell
    . "$env:TEMP\opencode\psinit.ps1"
    q '. "$env:TEMP\opencode\psinit.ps1"; vg all'
    ```
    Note the prelude is dot-sourced **twice**: once for the outer 5.1 (which defines `q`), once
    inside the pwsh snippet (which needs `vg` and the encoding fix). pwsh is **7.6.7**, a Store
    install, so it is already newer than any 7.6.6 — do not "upgrade" it. It is *not* faster than
    5.1 (638 ms vs 431 ms per process) and it does **not** fix Cyrillic by itself: it inherits
    `cp866` from the parent console, and `chcp 65001` does not touch
    `[Console]::OutputEncoding`. The prelude is what makes the output clean; `q` is for the
    modern syntax and for scripts that need PS7 behaviour.
  - It exists because the harness runs `powershell -NoProfile`, so `$PROFILE` is never read —
    do not "fix" this by adding things there instead.
  - **Every `.ps1` under `tools/` must stay ASCII-only.** PS 5.1 reads a script *without a BOM*
    using the ANSI codepage (cp1251 here), so one Cyrillic character anywhere — even in a
    comment — is `ParserError: TerminatorExpectedAtEndOfString`, not a cosmetic glitch. That is
    why `psinit.ps1` builds the repo path at runtime with
    `Join-Path ([Environment]::GetFolderPath('UserProfile')) ...` instead of writing the user
    name out, and why `fs_smoke.ps1` never quotes Russian error strings.
- `powershell -File tools\dev.ps1 <check|build|smoke|run|core|kill|all|clean|dist|publish>` — **use this
  instead of calling cargo by hand.** One call kills the stray `vanguard_os`/`vanguard_core` (they lock
  `target\debug\*.exe`), runs cargo with stdout/stderr redirected to files, prints every
  `error`/`warning:` line plus the elapsed time, and exits **truthfully** (0 = clean, 1 = findings).
  `all` is the pre-commit gate: check + build + `tools\fs_smoke.ps1` (64 checks against the core
  over raw TCP), ~10 s warm. `run` and `core` build first and then start the binary with the repo
  root as CWD — remember the CWD rules below. `-keep` skips the kill step when the app must stay
  open.
  - **Cleanup is automatic** (`Invoke-GcArtifacts` + `Invoke-GcTarget`, run ahead of the command
    switch, so no subcommand has to be remembered): each invocation drops stale
    `vanguard_tmp_*`/`vanguard_app_*`/`vanguard_script_*` (7 days), `src\`+`tools\*.rs.bak`
    (7 days) and `%TEMP%\opencode\*.txt` scratch logs (1 day); `target\` cargo-cleans itself once
    it passes **4 GB** — at most once per 24 h, only for the commands that rebuild anyway
    (`dist` calls `Invoke-GcTarget` explicitly), and **never during `check`**, whose 0.42 s must
    not pay the ~370 ms size walk (measured over ~5k files). A fired tier 2 costs the *next* build
    a full rebuild (~60 s) — that is the price of never running `vg clean` by hand. Overrides:
    `VANGUARD_GC_HOURS`, `VANGUARD_GC_LIMIT_GB`.
    The globs deliberately exclude `vanguard_gen_*.py` (the `/apps` registry) and
    `vanguard_notes.txt`/`vanguard_settings.json`/`vanguard_dialogues.jsonl` (user data) — a
    loose `vanguard_*` would eat all of them. Tier 2 also skips while either binary is running
    (`target\*.exe` locked). `clean` just forces both tiers: no age, no threshold, no throttle.
  - **`dist` = the one-file distribution**, `dist\vanguard_os.zip` (4.02 MB, verified): release
    build with `RUSTFLAGS=-C target-feature=+crt-static`, stage `vanguard_os.exe` + `README.txt`
    (Russian, copied from `tools/dist_readme.txt` — it lives outside the `.ps1` because that file
    must stay ASCII), start the **staged** exe as `--core`, ping `127.0.0.1:7331` until
    `{"kind":"pong"}`, stop it, zip. Measured: the dynamic build imports `vcruntime140.dll` (needs
    the VC++ Redistributable), the static one has system DLLs only, 8.95 → 9.09 MB; the zip is
    4.02 MB. Two traps it encodes: the verdict is read **before** `Stop-Process` (killing first
    flips `HasExited` and makes every success read as a crash — that is how the first run failed
    with the exe working all along), and the flag is set per-invocation, so nothing else flips
    the release cache — but a hand-run `cargo build --release` *without* it pays one full ~90 s
    rebuild back.
  - It encodes the Windows trap below so you do not have to re-derive it: cargo writes
    `Finished ...` to **stderr**, so `2>` under `$ErrorActionPreference='Stop'` raises
    `NativeCommandError` on a *successful* build. `Invoke-Cargo` relaxes the preference for that
    one line and decides by file content, not by the stream. Second half of the same trap:
    `Write-Output` inside a function lands in the success stream and is swallowed by
    `$ok = Invoke-Cargo ...` — progress lines must be `Write-Host`.
- `cargo check` — the only fast verification. There is no lint/fmt/typecheck config, no CI, no
  codegen. `cargo test --lib` runs the **lib's unit tests** — the formula engine's 16 tests
  (`src/core/formula.rs`), the file explorer's, the local NN's 9 tests (`src/core/nn.rs`), the AI
  stream's 13 (`src/ai_core.rs`, two of them real HTTP against a fake SSE server) and the rest,
  **55 passed / 3 ignored** total (2026-11-09). All three ignored ones are live probes: the slow
  Ollama network probe, `live_ollama_autostart` (starts the real daemon) and `live_chat_round_trip`
  (a real 20–40 s answer through the model).
  - **On Windows, `cargo check 2>&1` from PowerShell exits with code 1 even on success**: `2>&1`
    merges cargo's (empty) stderr into the PowerShell error stream, and PS 5.1's
    `NativeCommandError` then sets `$LASTEXITCODE = 1`. The tell is the line
    `Finished dev profile ...` with no `error`/`warning:` lines above it — trust that, not the
    exit code. To get a truthful exit code, redirect to a file: `cargo check > $env:TEMP\c.txt`
    then inspect `$LASTEXITCODE`, or grep the file for `^(error|warning)`.
- `cargo run` — with `default-run = "vanguard_os"` this builds and opens the maximized GUI
  window (blocks; Windows-targeted). It does **not** launch the core: the shell spawns
  `vanguard_core.exe` itself the first time it needs it (`ipc_client::spawn_core_process`),
  looking for it next to its own exe — so both binaries must be built (`cargo build` builds
  both) and run from `target/debug` (or any dir holding both). You can also start the core
  yourself first; the shell will just connect instead of spawning.
- `cargo run --bin vanguard_core` — run the core alone, no GUI. It prints `vanguard_core:
  не удалось занять 127.0.0.1:7331` to stderr and exits if the port is taken. Handy for
  debugging IPC: it keeps running after the shell closes, so a second `cargo run` reuses it.
- UI is verified manually only. The boot animation auto-advances to `Ready` and then **stops
  until you press a key**; the desktop and the command input line only appear after that. A
  window sitting on "PRESS ANY KEY" is normal, not a hang.
  - Do **not** try to drive the GUI with `PostMessage`/`SendInput` from a script: egui/winit
    ignores injected input unless the window has real OS focus, and `SetForegroundWindow` from
    a background process is blocked by Windows. Typing into it that way produces garbage (VK
    codes interpreted through the *Russian* layout) and can leak keystrokes into whatever
    window *does* have focus — including a game. Test IPC against the core directly over TCP
    (`{"cmd":"ping"}` on 127.0.0.1:7331) and leave GUI clicks to a human.

## Build state — re-run before trusting this

`cargo check` (and `cargo build`) pass with **no warnings**, covering the lib plus both bins.

`app.rs`, `ai_core.rs` and `Cargo.toml` change often, so re-run `cargo check` yourself rather
than assuming this snapshot still holds. `ipc.rs` is the one file where a "harmless" edit breaks
the wire silently — see the IPC section below.

## Working efficiently here — measured, not assumed

Compilation is **not** the bottleneck: `git status` 0.04 s, `cargo check` 0.42 s warm /
1.9 s after a source edit, `cargo build` 3.8 s. All of it fits in one shell call. What costs
time is the **number of round trips**, so the rules below are about calls, not seconds.

| rule | why |
|---|---|
| batch independent tool calls into one block | edits to different files, `git` + `cargo`, scan + read — every separate call is another full reasoning pass |
| one precise probe instead of three guesses | fixing the `pwsh -Command` quoting took three attempts where writing a file and running it once would have settled it; the em-dash hunt was the same shape |
| `vg check` while iterating, `vg all`/`vg publish` only at the end | 0.42 s warm against a full gate with 46 smoke checks |
| commit through `vg publish -m <msg> -- <paths>` | gate + `git add` + `git commit` in **one** call; the gate runs first, so an unbuildable tree cannot be committed |
| no prose between steps of one task | intermediate reports are tokens, and tokens are the thing that is actually slow |

`cargo check --all-targets` is the only verification of the GUI/wire (`cargo test --lib` covers
the lib's pure-logic modules — formula engine, file explorer and the local NN), so the
fastest correct loop is: edit → `vg check` → `vg publish`.

### Installed tooling — gh 2.102.0, jq 1.8.2, hyperfine 2.0.0 (2026-10-20)

All three via `winget --scope user`. None of them is visible to a shell that started before
they were installed; refresh the path first:

```powershell
$env:Path = [Environment]::GetEnvironmentVariable('Path','Machine') + ';' + [Environment]::GetEnvironmentVariable('Path','User')
```

**Every quoted argument must go through `q`.** PS 5.1 strips embedded double quotes when it
builds a native command line, so `& jq -r ".models[] | .name"` reaches jq truncated at the
first `"`, and `hyperfine "cargo check --all-targets"` fails the same way. Both work through `q`:

```powershell
. "$env:TEMP\opencode\psinit.ps1"
q '. "$env:TEMP\opencode\psinit.ps1"; curl.exe -s http://localhost:11434/api/ps | jq -r ''.models[]? | .name'''
```

Measured with hyperfine (1 warmup, 3 runs): `cargo check --all-targets` = **398.6 ms ± 9.1 ms** —
the 0.42 s Stopwatch figure above, now with a spread.

`gh` is installed but **not authenticated**: `gh auth login` is a browser flow and has to be run
by hand. Until then nothing gh-shaped works — no releases, and the duplicate `Vanguard_os_`
repository stays, since deleting it needs a `delete_repo` scope the current token lacks.

Avoid `Test-NetConnection` inside scripts: it dumps CLIXML progress records to stderr. Prefer
`curl.exe -s -o NUL -w "%{http_code}"` or a raw `TcpClient`.

## No console output

Progress in the GUI is shown **only** in the chat (`ai_text_area`); the boot banner and the
`println!`-duplicates in `send_ai_query` were removed. The one remaining `println!` is a `None`
fallback in `src/core/shell.rs` for when `shell.log_tx` is unset, and `ai_core.rs:43` matches
only because `println!` appears inside the prompt's JSON example string.

The **core** (`src/bin/core.rs`) does write to stderr with `eprintln!` — but only for "couldn't
bind 7331" / "accept failed". That is deliberate: when autostarted by the shell it is spawned
with `Stdio::null()` and `CREATE_NO_WINDOW`, so nothing reaches a console. Run
`vanguard_core.exe` by hand from a terminal and those lines are the only diagnostics there is.

## AI request pipeline — read before touching `app.rs`

The wiring spans several places and is easy to half-break:

- `VanguardOSApp::new` creates the only channel (`mpsc::channel::<AiEvent>()`), keeping the tx in
  `ai_event_tx` and the rx in `ai_channel_rx`. Keep both in sync with
  `ai_core::spawn_ai_request(.., Sender<AiEvent>, ..)`.
- Flow: input line (in `update()`) → `send_ai_query` → `shell.handle_command` →
  `ShellAction::AiStreamAllowed` → `spawn_ai_request` starts a **detached background thread** →
  events land in the channel → `check_ai_stream` drains them with `try_recv` **on every
  `update()` frame**. That drain is **unconditional** (no `is_ai_streaming` gate) so a `/run`
  log sent from a background thread is not stuck until the next AI request; `is_ai_streaming`
  only decides whether a new prompt is accepted. The worker thread never touches
  `ai_text_area`; output appears only because `update()` keeps looping. If AI output seems
  stuck, look at `check_ai_stream` / `is_ai_streaming`, not at the HTTP thread.
- egui is **repaint-on-demand**, and every `ctx.request_repaint()` in `app.rs` lives inside a
  window that is closed by default — so nothing repaints while idle. `update()` therefore
  calls `ctx.request_repaint()` whenever `is_ai_streaming || shell.bg_tasks > 0`. Drop that
  guard and AI streaming plus `/run` output stall until the next mouse move.
- Responses are **SSE-streamed**: the body carries `"stream": true`, and `stream_sse`
  (called from `spawn_ai_request`) walks `data:` lines off `Body::into_reader()`
  (ureq `BodyReader: io::Read`), accumulating `choices[0].delta.content` until `data: [DONE]`.
  Verified shape on Ollama: `data: {json}` separated by blank lines, terminator `data: [DONE]`.
- Each change emits `AiEvent::Delta(preview)` where `preview` is the **full** current text, not
  an increment — so the UI rewrites its region from scratch every time and a lost chunk costs
  nothing. `extract_preview` (`ai_core.rs`) cannot use `serde_json`: the object only becomes
  parseable once closed, and waiting for that is exactly what streaming must avoid. It byte-scans
  for `"text"`, skips whitespace/colon, then walks to the first unescaped `"`, and finally
  unescapes via `serde_json::from_str::<String>(&format!("\"{}\"", slice))`. While the model is
  still emitting the JSON header (~first 15 of ~37 chunks) the preview is empty and nothing
  appears — that is expected, not a hang.
- **Thinking indicator** (`AiEvent::Thinking`, added 2026-10-29): with full reasoning the first
  ~350 chunks carry `delta.reasoning` and **no** `delta.content`, so the chat used to sit dead
  silent for 10–30 s and read as a hang. `stream_sse` now sends `Thinking` **once** per stream on
  the first non-empty reasoning chunk while `accumulated` is still empty (hundreds of reasoning
  chunks follow; neither side wants them). The handler does the minimum: if `ai_stream_marker` is
  `None`, it sets it and pushes `>> [CORE] Модуль думает...` — i.e. it **opens the preview region
  itself**, so the first `Delta`, `ExecuteAction`, `Error` or `Cancelled` erases the indicator with
  the very same `truncate(marker)` they already use. That is why no extra state field exists and
  why a repeat `Thinking` is a no-op (`marker.is_some()`). Thinking-off configs emit no reasoning
  chunks, so `none` never shows the line.
- **The indicator counts seconds** (`AiEvent::ThinkingTick(u64)`, added 2026-11-09): the static
  line read as a hang for the whole 20–40 s of full thinking, which is the one complaint a fixed
  string cannot answer. `stream_sse` now sends a tick **at most once per second, only while
  `accumulated` is empty** (so it stops on its own the moment content starts, and the first `Delta`
  erases it through the same `truncate(marker)`). The handler rewrites the region in place and
  picks the wording from what is already there — `>> [CORE] Модуль думает... N с` when `Thinking`
  opened it, `>> [CORE] Жду ответа от модели... N с` when the tick had to open it itself (a
  non-thinking model, or the cold 6 s VRAM load before the first token). Measured live 2026-11-09
  on `qwen3.5:9b`: `script(python) за 7.4 с, thinking=true, тиков=4`, and `live_chat_round_trip`
  asserts the ticks are strictly increasing — a counter that repeats or goes backwards is worse
  than no counter.
- **`AiEvent::Token` is marker-aware** (2026-11-09): it used to be a plain `push_str`, so a token
  arriving *while* a stream was in flight was silently erased by the next `Delta`'s
  `truncate(marker)`. That mattered as soon as the core started explaining itself mid-stream
  (`>> [CORE] thinking израсходовал окно контекста — повторяю...`, `>> [CORE] поднимаю локальную
  Ollama...`): the user paid for a double wait and never learned why. The arm now follows the
  `ActionOutput`/`Executed` idiom — `insert_str(marker, text)` plus `marker += text.len()`. Do not
  "simplify" it back to `push_str`.
- `app.rs` holds `ai_stream_marker: Option<usize>` = `ai_text_area.len()` captured on the first
  `Delta`. Every `Delta` truncates back to it and rewrites `"V: " + preview`; `ExecuteAction` and
  `Error` truncate to it before pushing the final output. The `V: ` is **duplicated on purpose** —
  it mirrors `src/core/shell.rs:229`'s `format!("V: {}\n", text)`, otherwise the line jumps 3 chars right
  at completion. Removing the marker makes the chat show the preview *and* the answer stacked.
- `is_ai_streaming` is cleared only by `AiEvent::Finished`, `AiEvent::Error` or `AiEvent::Cancelled`. If it never
  clears, every later prompt is rejected with "Предыдущий нейро-поток еще активен" until restart.
  `spawn_ai_request` therefore builds an `Agent` with `timeout_global(120s)` — ureq's default
  timeouts are **all `None`**, so dropping that line reintroduces the permanent lockout. Do not
  inflate this value casually: while it runs, `is_ai_streaming` holds the terminal shut.
- **Cancellation** (⏹ button in the terminal/AI panel, Esc during a stream): `request_ai_stop`
  raises the `Arc<AtomicBool>` passed into `spawn_ai_request`; `stream_sse` checks it **at the top
  of every loop iteration** — i.e. at a chunk boundary, so it is near-instant while tokens flow and
  otherwise waits for the next chunk or the 120 s timeout (a blocking read cannot be interrupted by
  a std flag; claiming "instant" would be a lie). On the flag it returns `SseOutcome::Cancelled(partial)`,
  and the worker turns that into `AiEvent::Cancelled(text)` carrying **display text** (parsed
  `TextResponse` or `extract_preview`) — raw JSON must never reach the chat — and `return`s
  *before* `Finished`. The **UI unlocks only when `Cancelled` arrives**, not at button press:
  unlocking early would let a new stream start while the old worker still pushes events into the
  same channel. Non-empty text is pushed as `format!("V: {}\n", text)` into both chat and history;
  an empty one pops the trailing user message like `Error` (no answer ever arrived). The flag is
  re-armed to `false` in `send_ai_query_text` *and* by every terminal event, so a stop that lost
  the race cannot kill the next stream. Esc is consumed in `update()` **before windows draw**, but
  only while `is_ai_streaming` — an unconditional consume would steal Esc from the AI panel, the
  file explorer and the desktop menu.
- `DronePersonality` is **hardcoded inline** in `send_ai_query` (loyalty/irritability/energy as
  constants). There is no personality field on the app; telemetry is not fed into it. The large
  commented-out block just above those constants references a nonexistent `self.personality` and
  `DronePersonality::new()` — **do not uncomment it**, it does not compile.
- `AiEvent::ExecuteAction` → `shell.execute_ai_action(action)`; the returned `String` (reply text
  for `TextResponse`, the "created script, run with `/run <id>`" log otherwise) **must** be pushed
  into `ai_text_area`. Discarding it hid the AI's answers entirely and stopped
  `save_code_if_exists` from ever seeing generated code, since it scans `ai_text_area`.
  - **One branch does not run locally.** If the action is `CreateScript` with `language == "rust"`,
    `app.rs::check_ai_stream` does *not* call `execute_ai_action`. It prints a placeholder, spawns
    a thread that sends `Request::CompileRust` to the core, and the reply comes back later as
    `AiEvent::ActionOutput` (see the IPC section below). `execute_ai_action`'s own `rust` arm is
    now only a fallback for when the core is unreachable — keep the two in sync.
  - **Python auto-runs since 2026-10-28** (user: «полностью пишет за меня»). The `python` arm no
    longer prints "запусти `/run <id>` вручную": it writes `vanguard_gen_<id>.py` **and** spawns a
    background thread that runs it via `VanguardExecutor::execute_script`, holding `bg_tasks` so the
    frame repaints until the log lands — the exact `/run` contour. The reply string ("создан и
    запущен ID: …") returns immediately, **without** claiming "вывод ниже" (the output is no longer
    synchronous). The script still lands in the registry, so `/run <id>` / `/apps` still see it.
    Rust stays compile-only (rustc), bash stays write-only — auto-run is python-only on purpose.
  - **The output feeds back into the model — this is the vibe-coding loop** (added 2026-10-29, user:
    «может ли она вайбкодить» + «да, полный цикл»). The auto-run thread sends its log (stdout on
    success, **traceback** on crash) as a new `AiEvent::Executed`, *not* `Token`. `check_ai_stream`
    pushes it into `messages` via `push_assistant` **and** into the chat, mirroring `ActionOutput`'s
    marker-insert logic. That is the whole loop: model writes → runs → **sees its own traceback in
    context** → on «почини его» it reads the real error and emits a fixed script. Without `Executed`
    the log went only to chat (`Token`) and the model never knew its script crashed. Two consecutive
    `assistant` turns result (the hollow "Создан ID" then the log) — valid OpenAI-format, no
    alternation assumed by `build_request`, which copies `(role, content)` verbatim.
  - **Auto-repair of a crashed script** (added 2026-10-29, «что думаешь делать»): the loop above
    still needed a human to say «почини его». Now a **failed** auto-run (`execute_script_checked`
    returns `failed = true`, i.e. non-zero exit) raises `VanguardOSApp::repair_pending` and the app
    re-sends a repair prompt **by itself**, up to `REPAIR_LIMIT` (= 2) times per user request. The
    pieces, and the two traps they exist to avoid:
    - `AiEvent::Executed { log, failed }` carries the failure flag (was `Executed(String)`); the
      `failed` arm stashes `Some(repair_prompt(&log))` — a short prompt whose tail is the last 800
      chars of the traceback (the full log is already in history from `push_assistant`).
    - **Deferral is mandatory**: `Executed` arrives from the auto-run thread and can *outrun*
      `Finished`. Firing immediately would hit `send_ai_query_text`'s «Предыдущий нейро-поток ещё
      активен» rejection. So `maybe_fire_repair()` (called right after `check_ai_stream()` every
      frame) only sends when `!is_ai_streaming && !ai_stop_pending`, otherwise puts the prompt back.
    - The attempt counter **resets on user input only** — in `send_ai_query` (terminal) and the AI
      panel submit, *not* in `send_ai_query_text`, because that is also the path `maybe_fire_repair`
      itself uses; resetting there would make the repair loop infinite. Esc (`ai_stop_pending`)
      suppresses a pending repair, and a non-failed run clears nothing (loop just ends).
    - Result: model writes → runs → sees traceback → **auto-fixes and re-runs** up to 2× without
      any human prompt, then stops. A model that answers with `TextResponse` instead of `CreateScript`
      also ends the loop naturally (no `Executed` ever fires).

## Module map

Layout follows the process split — engine in the lib, GUI in the shell binary:

- `src/lib.rs` — `vanguard_os_lib`. Declares `ipc`, `ai_core` and the `core` block
  (`shell`/`executor`/`telemetry`/`apps`). Both binaries depend on it; that is the only way
  they share types.
- `src/ipc.rs` — the IPC protocol and nothing else: `Request`/`Response`/`Event` enums
  (serde, `tag = "cmd"`/`"kind"`, `snake_case`) plus `CORE_PORT` (7331) and `core_addr()`.
  Single source of truth for the wire format. Add a request here first, then a handler in
  `bin/core.rs`, then a caller. The `Fs*` requests (file explorer) also carry their payload
  types here (`FsEntry`/`FsListing`/`FsFile`) — see the file-explorer section below. Hardware
  payloads live here too (`DeviceEntry`/`VirtualDriver`/`DeviceView` for `HwDevices`/
  `SetDriver`) — see "Windows-like surface" below.
- `src/ai_core.rs` — the AI request, split into three: `build_request` (env config, message
  assembly, body — **pure, no I/O**, returns `Err(String)` instead of sending events),
  `spawn_ai_request` (thread, agent, POST, non-2xx check) and `stream_sse` (the SSE reader),
  plus `extract_preview` and the `VanguardAction` JSON protocol. Non-2xx does not reach here as
  an error (the agent is built with `http_status_as_error(false)`), the status is checked
  before parsing. Both error paths now `return Err` and the caller sends `AiEvent::Error` —
  **neither sends `Finished`**, which is exactly what they did when they sent the event
  themselves; do not "fix" that into a `Finished`. Lives in the lib because the future
  `vanguard_ai` assistant will reuse it; the shell calls it over an in-process channel, not IPC.
- `src/core/shell.rs` — `VanguardShell::handle_command` parses `/…` **and bare terminal
  commands** (`term_bare_command`, `term_cwd`/`term_prompt`, slow tools via `term_run_tool`)
  and returns a `ShellAction`; `execute_ai_action` carries out AI-requested work. Still called
  from the shell's `check_ai_stream`, but its `/run` and `rustc` paths are now also reachable
  through the core (see `bin/core.rs`).
- `src/core/executor.rs` — runs `vanguard_gen_<id>.py` through `python` (`python3` on
  non-Windows). Used by both processes.
- `src/core/apps.rs` — installed-app registry: `AppManifest`, `scan_apps`/`install_app`/
  `uninstall_app`/`launch_app` over `apps/<id>/` (`store/` is the tracked catalogue) — see
  the "Windows-like surface" section below.
- `src/core/launcher.rs` — C#-мост запуска `vlaunch`: собирает `tools/vlaunch.cs` csc'ом в
  `vanguard_launch.exe` (пересборка по mtime исходника) и шлёт ShellExecute — `runas`
  (UAC)/`aumid`/`clsid`/`shell`. Зовётся ядром для `Request::ShellExec`; вызывающий держит
  `bg_tasks`, потому что на `runas` ответ ждёт пользователя в UAC-диалоге. Три палки —
  в разделе «C#-приложения и C#-мост запуска» ниже.
- `src/core/ollama.rs` — единственный источник правды о локальном демоне Ollama:
  `exe_path()` (override `VANGUARD_OLLAMA_EXE` → `%LOCALAPPDATA%\Programs\Ollama` →
  `ProgramFiles`/`(x86)` → PATH), `listening(host, port, timeout)` (перебор резолвнутых адресов —
  демон слушает только IPv4, а `localhost` отдаёт сначала IPv6) и `spawn_serve()` (null stdio +
  `CREATE_NO_WINDOW`). Им пользуются оба потребителя: `ai_core::ensure_local_backend` (автостарт)
  и `src/settings.rs` (галочка в окне «Настройки»). Копий было две, и они уже разошлись
  списками кандидатов — не разводить снова.
- `src/core/telemetry.rs` — background thread sampling CPU/RAM/disk into
  `Arc<Mutex<SystemMetrics>>` every 500 ms; the UI reads that guard, never calls sysinfo
  directly. Each process spawns its own daemon — the core's is for `/hardware`, the shell's
  for the desktop graphs.
- `src/bin/core.rs` — `vanguard_core` main: binds `127.0.0.1:7331`, one thread per connection,
  each with its own `VanguardShell` (independent dialogue history). Maps `Request` → work:
  `Shell` → `dispatch_shell`, `RunScript`/`CompileRust` → background thread streaming
  `Event::TaskLog` back over the same socket, the rest synchronously — including all seven `Fs*`
  handlers (inside `resolve_path()`, see the file-explorer section) and the hardware pair
  `HwDevices`/`SetDriver` (`hw_devices` via PowerShell + the 60 s `PS_CACHE`; `set_driver`
  rewrites `drivers/<id>/driver.json`). `send()` swallows write errors on purpose — a client
  that disconnected mid-stream must not panic the core.
- `src/main.rs` — `vanguard_os` main: spawns the shell's telemetry daemon, then
  `eframe::run_native`. `#![windows_subsystem = "windows"]`, prints nothing to stdout.
- `src/app.rs` — `VanguardOSApp` implements `eframe::App`; owns boot stages, all windows
  (grouped in `VanguardWindows`), the AI stream, the IPC client calls, and the command input
  entrypoint (`send_ai_query`). The desktop itself was extracted to `desktop.rs`; `app.rs` only
  builds a `DesktopHost` each frame and executes the returned `DesktopIntent`s via
  `apply_desktop_intent`. It still owns the `fs: FsExplorer` field; every line behind that
  field lives in the child module right below.
- `src/app/fs_explorer.rs` — the "Файлы" window: `FsExplorer`, the `FsKind`/`FsReply` pair that
  tells the background thread what to parse, the `fs_*` IPC helpers and `draw_fs_window`, itself
  split into five free functions (`fs_row_path`, `fs_row_actions`, `fs_panes`, `fs_row_status`;
  the two panes live inside `fs_panes`) over two shared ones (`fs_named_input`, `fs_btn_create`).
  There is no `fs_apply` any more: **no `Fs*` call runs on the UI thread**, so the old
  `match fs_call { Ok => reload, Err => status }` became `fs_spawn` + `fs_drain`.
  The Windows-like rework (2026-10-27) added the `view`/`sort`/`hidden` state machine
  (`fs_build_view`/`fs_rebuild_view`, unit-tested), `fs_keys` (F5/F2/Delete/Esc/arrows),
  the row context menu and the address line — see its own section below.
  - **It is a child module of `app`, not a sibling:** `mod fs_explorer;` is declared *inside*
    `app.rs`, which resolves to `src/app/fs_explorer.rs`. Private fields of `VanguardOSApp` are
    visible only in the declaring module **and its descendants**, so a sibling registered in
    `main.rs` would need `pub(crate)` on every field it touches.
  - The helpers stay **free functions taking `&mut FsExplorer`**, not methods: the window calls
    them from inside `VanguardWindow::show()`, where `&mut self` is already taken by the window
    itself (same trick as `walk_history`).
- `src/ipc_client.rs` — the shell's side of IPC: `call()` connects, autostarts `vanguard_core.exe`
  if nothing is listening (3 s of retries, spawned with `CREATE_NO_WINDOW`), sends one request,
  and reads responses **until a final `Ok`/`Err`/`Pong`** — see the warning below.
- `src/desktop.rs` — the whole desktop surface: wallpaper, icon grid, context menu, taskbar,
  Start menu and the clock/calendar popup. It **owns no windows, shell or chat**: it reaches
  them through `DesktopHost` (a struct of borrows for one frame) and returns
  `Vec<DesktopIntent>` for `app.rs` to run. Its geometry is drawn against the real viewport
  (see "Desktop layout and widgets" below), never against a constant.
- `src/ui_window.rs` — thin `VanguardWindow` wrapper over `egui::Window`; carries `minimized`,
  which egui has no native concept of (`show()` just returns early). Also holds
  `WindowId` (the window enum) and `VanguardWindows`, which groups all eleven windows so the
  taskbar can enumerate them via `WindowId::ALL`. Adding a window touches **seven** places:
  the enum, `ALL`, `glyph()`, `label()`, the struct, `new()`, `get()` and `get_mut()` — the
  last two are match arms, so a missed one is a compile error, not a silent ghost.
- `trainer/vanguard_train.py` — QLoRA self-finetune on the app's own dialogues; launched by
  the Neural Trainer window (`app.rs::start_trainer`) through `python`, logs stream to the GUI
  chat line by line exactly like `/run` does.
- `browser/` — the web browser, stage 1: `server.py` (FastAPI on 127.0.0.1:8787: static
  frontend + core TCP bridge + web proxy) and `src/main.ts` bundled to `static/app.js` by
  esbuild. **Not an egui window** — the shell only spawns the server and opens the system
  browser; see the "Windows-like surface" section below.
- `*.rs.bak` are generated artifacts, not source (see below).

## IPC — the one rule that is easy to get wrong

`ipc_client::call` must stop reading at the **final** response (`Ok`/`Err`/`Pong`). The core
serves each connection in a loop waiting for the *next* request, so the socket stays open; if
the client read to EOF it would block until the 30 s read timeout on every call. Events
(`Event::TaskLog`) always precede the final `Ok` for their request — one `/run` = N events
then `Ok("<< TASK DONE >>")`. `saw_final` + `break` in the match arms is what makes this work;
do not "clean it up" into a plain `for` loop.

Two more invariants:

- **The file explorer's IPC is background too — and drained unconditionally.** `fs_spawn`
  (`app/fs_explorer.rs`) `fetch_add`s on the same `bg_tasks`, hands the reply to a channel, and
  `VanguardOSApp::fs_drain` reads it back `fetch_sub`ing afterwards. `update()` calls `fs_drain()`
  right after `check_ai_stream()` with no gate: `busy`/`pending` do the gating, not the frame.
  Moving the drain into `draw_fs_window` would strand a reply if the window closed mid-flight;
  decrementing before the read would let egui sleep on an unread result. It also means opening
  «Файлы» no longer freezes the window for the ~3 s an uncached `C:\` listing used to cost.

- **Heavy work is async and holds `bg_tasks`.** `app.rs::try_core_run` and the AI's Rust-compile
  path both `fetch_add` on `shell.bg_tasks` before spawning the IPC thread and `fetch_sub`
  after sending the reply. `update()`'s repaint guard reads that counter, so dropping it stalls
  `/run` output and compile results until the next mouse move — the same failure mode as the
  `is_ai_streaming` guard above.
- **A reply can arrive after a new stream started.** `AiEvent::ActionOutput` (compile result)
  is inserted *at* `ai_stream_marker`, not appended, and the marker is shifted by the inserted
  length — otherwise the next `Delta` truncation would delete the result. It also does not go
  into dialogue history: `ExecuteAction` already pushed a placeholder when it dispatched the
  compile.

## Desktop layout and widgets

Geometry is drawn against the **real viewport**, read every frame at the top of
`app.rs::update()` from `ctx.screen_rect()` — not from a constant. That is the whole reason
the desktop survives maximize, resize and F11: the taskbar, Start menu and clock popup all
take `DesktopHost::win_w`/`win_h`, and that pair *is* this rect. 1024×768 stays the
**reference size** (`app::BASE_W`/`BASE_H`, the same numbers `with_inner_size` gets in
`main.rs`); the boot logo center is scaled proportionally from `BASE_CX`/`BASE_CY` (512/284),
so at the reference size nothing moved when this became dynamic. **A regression check is
therefore still 1024×768**: if the taskbar or the boot screen shifts at that size, the
scaling drifted.

What reads which size:

| element | source |
|---|---|
| wallpaper, grid, watermark | `ui.max_rect()` in `draw_wallpaper` |
| icon grid (number of rows) | `ui.max_rect().height()` in `draw_icons` |
| taskbar, Start menu, clock popup | `DesktopHost::win_w` / `win_h` |
| maximized `VanguardWindow` | `ctx.screen_rect()` in `ui_window.rs::show` |
| first-open position of a window | `default_pos` scaled from the 1024×768 reference, then clamped inside the screen |
| boot logo / progress bar | `cx`/`cy` = viewport × (512/1024, 284/768) |

F11 toggles borderless fullscreen via `ViewportCommand::Fullscreen(bool)`. The flag is read
back from `i.viewport().fullscreen`, **never kept in app state** — Windows can leave fullscreen
on its own and a local flag would then lie. The window is resizable with
`min_inner_size = 1024×768`, so it cannot be shrunk below the size every constant above was
measured against.

`DesktopIcon` carries no `x`/`y` at all: `default_icons()` declares only `glyph`/`label`/
`hint`/`action`, and `draw_icons` places them by index. Adding an app means adding a
`WindowId`, one entry in `WindowId::ALL`, one `DesktopIcon` — and nothing else.

Widgets and features added on top of the original desktop:

- **Backend status** (taskbar, right, a single tray dot before the clock): green = Ollama answers,
  red = nothing on the endpoint. The flag is an `Arc<AtomicBool>` written by a **detached probe
  thread** started in `VanguardOSApp::new`, which does a TCP connect to the endpoint every 2 s.
  Probing inside `update()` would stall the frame on DNS + connect — do not "simplify" it away.
  The probe target comes from `ai_core::configured_url()`, which is also what
  `spawn_ai_request` uses; go through it instead of re-reading env, or the dot and the actual
  request can drift apart. `app.rs` reads the `AtomicBool` once per frame into
  `DesktopHost::backend_online`; the desktop never touches atomics itself. The full
  `model @ host:port` string lives in the Settings window, not on the taskbar.
- **Taskbar** (`desktop.rs::draw_taskbar`): one pinned-style button for **every** window in
  `WindowId::ALL` (open or not — closed ones show no status pill), plus Start, clock, tray dots and
  the show-desktop strip; right side shows `bg_tasks` and the streaming state. It enumerates windows
  through `WindowId::ALL` in `ui_window.rs` — **add a window there and to the `VanguardWindows`
  struct together**, otherwise it silently never appears. Clicks come back as
  `DesktopIntent::ToggleWindowMinimized` and are applied in `app.rs::apply_desktop_intent`, which is
  **also where a closed window gets opened** (Windows-11 behaviour): the intent only says "toggle",
  so if `is_open` were not checked there, clicking any closed app would silently flip
  `minimized` and do nothing — that bug shipped once already. A freshly opened Terminal additionally
  gets `focus_input_pending`.
- **Context menu** (right-click anywhere on the desktop): opens by storing the cursor position in
  `Desktop::menu_pos`; closes on a menu item, on Esc, or on `Response::clicked_elsewhere()`, which
  reacts to **primary clicks only** — a right-click relocates the menu instead of closing it.
  Menu items emit `DesktopIntent`s (focus input, open explorer, clear chat, `/hardware`, `/help`)
  rather than calling the shell directly, so the desktop stays free of `&mut self` on the app.
- **Hotkeys** (`desktop.rs::handle_hotkeys`): `F1` → `/help`, `Ctrl+L` → clear chat, `Enter` →
  focus the input line. The Enter handler is gated on `!ctx.wants_keyboard_input()`, otherwise it
  would swallow the Enter that submits a typed command. They are checked in `update()` *before*
  the windows are drawn — moving that check later changes which widget sees the key first.
- **AI panel** (`app.rs::draw_ai_panel`; Ctrl+Space / desktop menu «» Спросить ИИ» / a button in
  «Файлы»): a right-hand column over everything with the **same** `ai_text_area` feed and the same
  dialogue history as the terminal — readable from two places, written only through
  `send_ai_query_text`. Panel context («Файлы» path or notes) is **plain language prepended** to the
  user message (`ai_context_line`); slash-commands get no context (it would break
  `starts_with('/')`), and ↑/↓ history stores the raw text only. The «Файлы» button cannot call the
  panel itself — its window closure captures only `self.fs` — so it sets `FsExplorer::ask_ai` and
  `draw_fs_window` drains that flag right after the window is drawn (same pattern as `fs_drain`).
  `FsExplorer::current_path()` is the only outward face of the private `path` field (pretty string,
  empty at the virtual «Этот компьютер» level); `fs_pretty` stayed module-private for that reason.
  Both `draw_ai_panel` and the panel's context label avoid taking `&self` inside the window closure:
  a whole-struct borrow would collide with the field-level `&mut` captures (the label is computed
  into a local **before** the closure).
- **Links & system handlers** (`app.rs::sys_open`): URLs found in the chat feed become clickable
  buttons **under** the feed (`draw_chat_links` — a `TextEdit` cannot host clickable links), and a
  double-click on a non-text file in «Файлы» hands it to the OS handler (`fs_launch_external`; text
  extensions stay in the built-in editor, see `fs_text_ext`). `explorer.exe`, deliberately not
  `cmd /c start`: cmd re-parses its own command line and an `&` from a query URL would arrive as a
  command separator. No new dependency — the `open` crate is not in the local cargo cache.
- **Toasts** (`app.rs::draw_toasts`): bottom-right above the taskbar, live 6 s and fade; egui is
  repaint-on-demand, so an alive toast requests `request_repaint_after(400 ms)` or it would hang
  on screen until the next mouse move. "ИИ: ответ готов" is raised **only when the feed is not
  visible** (terminal closed/minimized and panel closed) — sitting in the terminal it would be
  noise; AI errors and core compile results toast unconditionally. Queue is capped at three.
- **Script Explorer** (`self.windows.scripts`): lists `vanguard_gen_*.py` and shows the selected
  file's source. RUN goes through `explorer_run` executed *after* `VanguardWindow::show` returns —
  `run_shell_command` borrows all of `self`, which would collide with the window's own
  `&mut self.windows.scripts`. Its status line lives in `explorer_status`, **not** in
  `ai_text_area`: writing to the chat from a window while a stream is in flight gets clobbered
  by the marker rewrite. The explorer's own state (`explorer_sel`/`explorer_code`/
  `explorer_status`) still lives on `VanguardOSApp`, not on `Desktop` — it is window state,
  not desktop surface.
- **File Explorer** (`self.windows.explorer`, «Файлы»): a real directory tree served by the core
  over IPC — **the shell never touches the filesystem here** (no `std::fs` anywhere in
  `draw_fs_window`) — the whole feature now lives in the child module `src/app/fs_explorer.rs`.
  Its state is one `FsExplorer` struct on `VanguardOSApp`, and its IPC helpers
  `fs_call`/`fs_reload`/`fs_leave`/`fs_up`/`fs_enter`/`fs_open_file`/`fs_save` are **free functions,
  not methods** — the same trick as `walk_history`: they run inside `VanguardWindow::show`'s
  closure, where `&mut self` is already taken by the window itself, and only `self.fs` is
  additionally captured (disjoint field capture, edition 2021). Requests are issued **inside** the
  closure for the same reason. List/read/write happen **only on a click**, never per frame, or every
  frame would pay for a TCP round trip. First open (and every re-open, tracked by `fs.loaded`,
  reset while the window is closed) issues exactly one `FsList`.

## Runtime file side effects — run the app from the repo root

Everything the app writes or globs uses a **relative path against the process CWD** — and after
the split there are **two processes with two CWDs**:

- **The shell** (`vanguard_os`) writes `vanguard_notes.txt`, and globs `vanguard_gen_*.py` for
  `/apps`, the LAUNCHER and the Script Explorer.
- **The core** (`vanguard_core`) is what actually runs `/run` and compiles AI Rust. When the
  shell **spawns** it via `ipc_client::spawn_core_process`, the child inherits the shell's CWD,
  so both see the same files. But if you start the core **yourself** from another directory
  (`cargo run --bin vanguard_core` from `src/`, say), its CWD differs and `/run` will report
  "file not found" for scripts the shell can clearly see. **Start the core from the repo root**
  (or let the shell spawn it) — that is the whole reason `cargo run` alone is enough.
  The file explorer no longer depends on the CWD at all (it now spans every drive), so a core
  started from `src/` lists the same disks as one started from the repo root.

Generated artifacts, all relative to the *core's* CWD: `vanguard_gen_<id>.py`,
`vanguard_tmp_<id>.rs`, `vanguard_app_<id>.exe`, `vanguard_script_<id>.bat|.sh`.

- Notes autosave: the Notes window writes `vanguard_notes.txt` whenever the text changes
  (`app.rs::update`, gated on `notes_dirty`) and reloads it at startup. The save is
  **not** tied to shutdown — `/exit` is `process::exit(0)`, so `eframe::on_exit` never runs and
  anything waiting for it would be lost. A failed save is reported in the GUI chat, not the
  console.
- `/apps` and the LAUNCHER window `glob("vanguard_gen_*.py")` to list apps; `/run <id>` executes
  one. No such file is tracked by git and none exist in a fresh checkout, so `/apps` prints
  "REGISTRY EMPTY" until something is generated — expected, not a bug. `/wipe` deletes every
  matching file, so it only ever destroys untracked, locally generated scripts.
- **Dialogue journal** `vanguard_dialogues.jsonl`: every `push_user`/`push_assistant` appends one
  JSON line (role/content/ts) via `src/core/shell.rs::log_dialogue_line` — that is the training dataset for
  the Neural Trainer. It is personal correspondence and stays git-ignored on purpose.
- **Local NN weights** `vanguard_nn.json`: written by `src/core/nn.rs` when the offline fallback
  (or `/nn train`) trains a model on the dialogue journal, reloaded on the next use. A local
  artifact like the scripts above — git-ignored; in a fresh checkout it trains on first use.
- The AI Python-code extractor in `src/core/shell.rs` only matches code fences tagged `python`.

`.gitignore` covers all of the above (`vanguard_gen_*`, `vanguard_app_*`, `vanguard_script_*`,
`vanguard_tmp_*`, `vanguard_notes.txt`, `vanguard_nn.json`, `*.rs.bak`, `/apps/` — installed apps are copies of
`store/` and stay local — и `vanguard_launch.exe`, который собирает C#-мост запуска), so a
clean checkout stays clean. The older note that
"`.gitignore` contains only `/target`" is long obsolete — do not trust it.

External tool requirements for those paths: `python` on PATH for `/run`, `rustc` on PATH for
AI-generated Rust (the **core** compiles with `rustc -O` — see `src/bin/core.rs::compile_rust`;
the shell's local `execute_ai_action` still has a `rustc` branch as a fallback when the core is
down, and both must stay in sync if you change compile flags). C#: `csc.exe` .NET Framework —
входит в каждую Windows, ни SDK, ни NuGet не нужны (и хелпер `vlaunch`, и `.cs`-входы); вход
`.csproj` дополнительно требует `dotnet` SDK в PATH (здесь стоит 10.0.302).

Slash-commands: `/help /apps /run <id> /hardware /nn [train] /wipe /reset /exit`. A message whose **first
word** is a bare terminal command (`help ? dir ls cd type cat cls clear echo start ipconfig
tasklist systeminfo ver whoami hostname`) is handled locally by `term_bare_command` — dispatch
is on `parts[0]` alone, so even "help me with X" prints terminal help instead of reaching the
LLM. Everything else that does not start with `/` is sent to the LLM.

## File explorer «Файлы» — all drives, sandbox removed (added 2026-10-14, jail cut 2026-10-18)

Eight requests in `src/ipc.rs` (`FsList`/`FsRead`/`FsWrite`/`FsCreate`/`FsMkdir`/`FsRename`/`FsCopy`/`FsDelete`)
and their handlers in `src/bin/core.rs`. Every path a client sends is now **absolute**
(`C:\Users\...`), and an empty `FsList.path` means the virtual level «Этот компьютер», where the
core answers with the drive letters it finds (`C:\`, `D:\` …). Every path still goes through
`core.rs::resolve_path()` before it may touch disk.

The old jail (`sandbox_path(root, rel)` against `canonicalize(current_dir())`) was removed on
purpose: with the project directory as the root, «Файлы» showed a folder instead of a computer.
What is left below is not a boundary any more — it is correctness, plus two guards against the
worst one-click accidents.

The shell side of the feature is background now: `fs_spawn` puts every `Fs*` call on its own
thread and `VanguardOSApp::fs_drain` reads the reply back — see the `bg_tasks` invariant in the
IPC section above.

### Windows-like rework (2026-10-27) — hidden files, sorting, Type column, address line, menu

The wire grew (`FsEntry` below), and the window grew around it. Split of responsibility, which
is the thing to preserve when touching any of it:

| piece | where | behavior |
|---|---|---|
| drive info (Win32) | `bin/core.rs` | hand-declared `extern "system"` FFI to **kernel32** — `GetDriveTypeW`, `GetVolumeInformationW` (label + FS type), `GetDiskFreeSpaceExW` (free/total) in `fs_drive_info`. No `winapi`/`windows-sys` in the tree: crates.io is unreachable (403) and nothing is in the local cargo cache. Any of the three may fail silently — the drive row is still served, only its numbers stay empty |
| file attributes | `bin/core.rs::fs_attrs` | **not** FFI: std already gives them on Windows via `MetadataExt::file_attributes()`. Populated per entry in `fs_list` |
| wire | `ipc.rs` | `FsEntry` + `attrs`/`label`/`dtype`/`free`/`total`/`fs_type`, all `#[serde(default)]` (old core must keep parsing); constants `FS_ATTR_HIDDEN`/`FS_ATTR_SYSTEM`/`DRIVE_*`; helpers `is_secret`/`is_drive`/`drive_kind` |
| hidden filter + sorting | `fs_explorer.rs` | **UI state, never IPC**: the core always lists everything (`dir /a`-style) and always pre-sorts dirs-first. `FsExplorer::view` = `entries` after `fs_build_view(show_hidden, sort_col, sort_desc, query)` — rebuilt on a new listing, a header click, the «скрытые» checkbox or **every search keystroke**, **not** per frame (a per-frame sort would lowercase every name on every repaint). Status line counts what the filter hides and pluralizes by `fs_plural` (`"1 объект" / "2 объекта" / "11 объектов, ещё 3 скрытых"`) |
| columns | `fs_cols`/`fs_fmt_*` | «Имя / Тип / Размер / Изменён»; drives show volume label after `C:\`, free bytes in «Размер», FS type in «Изменён», Win32 kind in «Тип», plus a free-space bar under the name (green → yellow → red at 50 %/20 %) |
| address line | `fs_row_path` | `fs.addr` mirrors the core's path **only on a reply** (so typing is never clobbered) and reverts to the shown path when navigation fails; Enter navigates — it is not eaten by the desktop's global Enter hotkey because focus inside a TextEdit makes `wants_keyboard_input()` true |
| row context menu | `fs_pane_list` | `Response::context_menu`: Открыть / Переименовать / Копировать путь / Спросить ИИ / Удалить. `clicked()` in egui is **primary-only**, so a right click never moves the selection; the menu acts on the row it opened over. Drives get no rename/delete (the core would refuse anyway — showing them looks broken) |
| keys | `fs_keys` | F5 / F2 / Delete / Esc / ↑↓ / **Shift+↑↓ (расширение набора от якоря — `fs_sel_extend`)** / Home / End / **Backspace (вверх)** / **Alt+←→ (история, те же стеки, что кнопки ←/→)** / **Alt+D и F4 (фокус в адрес + выделение пути)** / Ctrl+F / Ctrl+C·X·V / **Alt+Enter (свойства)**, **Ctrl+A (выделить всё показанное)**, **Ctrl+Shift+N (новая папка — `fs_new_folder`, тот же вход, что кнопка и пустое место)**, **алфанаверитный ввод = type-ahead (`fs_sel_by_char`/`fs_sel_first_char`: последний `Event::Text` за кадр, без Ctrl/Alt — прыжок к следующему имени на букву с закольцовкой, набор схлопывается к строке)**, gated on cursor-over-window **and** `!wants_keyboard_input()` (or Delete would fire while editing the address line), consumed **before** the rows draw. `Enter` deliberately absent — `update()`'s desktop hotkey takes it first (that hotkey now skips `modifiers.alt`, see the properties row); `Alt+F4` is never seen (the OS closes the window before egui). The address focus is a deferred flag (`focus_addr`, same pattern as `focus_search`): `fs_keys` runs before the row exists, so the `request_focus` + manual `CCursorRange` select-all happen when the `TextEdit` is built — egui has no `Response::select_all` |
| two-step delete | `fs_delete_rows` | the button rule extended to the key: first press arms `confirm` with the **whole selection**, second spawns one `FsDelete` per armed name through `fs_spawn_batch`; moving the selection (or `fs_prune_sel`) disarms. `FsDelete` itself still has no such rule — only the GUI does |
| forward stack | `hist_back`/`hist_forward`/`hist_push` | the → button mirrors ←: going back pushes the current path onto `FsExplorer::fwd`, going forward pops it back into `hist`. **Any new navigation clears `fwd`** (Windows rule — after following a breadcrumb → goes dark), history capped at `HIST_MAX` = 64. Pure functions, unit-tested without a socket; `fs_back`/`fs_forward` only add `fs_leave` + spawn |
| selection in status | `fs_sel_info` | the status line appends live `«name» — 4.5 КБ` / `«src» — папка` / `«C:\» — Локальный диск · свободно X из Y` for one row, or `«N объектов · сумма»` (folders excluded — we never compute their size) for a multi-selection, whenever something is selected and still in `view`; `None` (no append) while `busy`/`failed` or for a stale selection, so the line never lies. Pure, unit-tested |
| empty-area menu | `fs_pane_list` | the pane gets a fill rect (pane remainder, min one row) after the entries: **left click clears the selection** (Windows behaviour), **right click** opens Создать папку / Обновить / ↑ Вверх / «Скрытые элементы» — the same actions, no object context. Fill height is computed from `PANE_H - rows`, so on a long list it is just the trailing blank row of the scroll |
| new folder | `fs_unused_name` + `sel_pending` + `fs_new_folder` | «＋ Папка», «Пустое место → ＋ Папка» **and Ctrl+Shift+N** all go through `fs_new_folder`: it picks a free default name (`«Новая папка»`, `« (2)»` …, case-insensitive over `view`, bounded by `view.len()+2` — pigeonhole), pre-fills it into the input line (F2-rename is then one click away) and stashes it in `FsExplorer::sel_pending`; it silently returns before any socket on «Этот компьютер» and while `busy` (unit-tested). `fs_apply_reply` selects it on the next listing where the name actually exists and **takes it in any case**, so a failed mkdir cannot leave a pending select attached to a foreign folder. Hidden on «Этот компьютер» (nothing to create there) |
| hover tooltips | `fs_pane_list` | every row now has `on_hover_text`: drives = kind · FS · free/total, files = type · size · modified, folders = type · modified, secrets additionally tagged «скрытый» |
| search | `fs_query_changed`/`fs_build_view` | a `TextEdit` right of the address bar filters `view` by **substring of the name, case-insensitive, current folder only** (no IPC, no recursion — honest simplification vs Explorer's recursive search). Every keystroke rebuilds the view **and** re-checks the selection: a row that fell out of the view drops `sel`+`confirm` (Delete/F2 must never target an invisible row). `Ctrl+F` focuses the box (`focus_search` flag — `fs_keys` runs before the row is drawn, so the focus can only be clamped on an already-built widget), ✕ or Escape clears. Status reads `«N совпадений по запросу …»` |
| properties dialog | `fs_props_open`/`fs_props_open_sel`/`fs_props_rows`/`fs_props_group_rows`/`fs_props_window` | ПКМ → «Свойства» **and Alt+Enter** open a separate `egui::Window` (fixed id `fs_props_window` — an id derived from the title would reset the position for every new object). The snapshot is now an **enum `FsProps`**: `One { path, entry }` (the original single-object dialog) or `Group { location, entries }` — **Alt+Enter over a multi-selection opens a combined dialog** («Свойства: 3 объекта» — object/folder/file counts plus a files-only total size via `fs_props_group_rows`; folders are never sized, so a folder-only set has no size row, and an empty `location` on «Этот компьютер» drops that row too). ПКМ on a row outside the set runs `fs_focus_row` first (same discipline as delete/clipboard), so it still opens that row's properties. Either way the dialog survives F5 and closes only via its own ✕ (`open` ⇄ `fs.props`). Rows are a **pure** `Vec<(label, value)>`: file = type/location/full path/size-in-bytes/date/attrs (no size row for folders — we never compute folder size, absence beats a lying «0 Б»); drive = kind/label/FS/total/used/free+%, with the volume block hidden when `total == 0` (an old core may omit it) and no free-space bar in the combined dialog. Drawn from `draw_fs_window` **before** the `is_open` check, so the dialog outlives the list window. Alt+Enter needed a gate in `desktop.rs::handle_hotkeys` (`!i.modifiers.alt`): that hotkey reads Enter **before** windows draw, so without it one Alt+Enter would both focus the terminal and open properties |
| clipboard | `fs_clip_set`/`fs_copy_path`/`fs_paste`/`fs_paste_dst`/`fs_clip_settle` + `FsExplorer::{clip, clip_cut_on_ok}` + `FsClip { paths, cut }` | **Ctrl+C / Ctrl+X / Ctrl+V** over the **whole selection** (`fs_sel_names`), ПКМ → «Вырезать»/«Копировать», a «⎗ Вставить» button (enabled only when the buffer holds something) and «Вставить» in the empty-area menu — four entrances, one pair of helpers. New eighth request `FsCopy { src, dst }` (a *variant*, so no `#[serde(default)]` — an old core answers «битый запрос»); the core's `fs_copy` reuses `apps::copy_dir` (now `pub`) and refuses the same four things `fs_rename` does: occupied target, missing parent, drive root, and a tree copied into itself. Buffer rules: paths are **captured at copy time** (paste lands in whatever folder is open then, as in Explorer), drive roots are filtered out **per item** by `fs_clip_set` (one bad item doesn't sink the set — the status says «пропущены»), the target is `fs_paste_dst` = current dir + last path component of the source, and a multi-path buffer pastes through `fs_spawn_batch` (one request per path, drained by `fs_apply_reply` — see the multi-select row). `clip_cut_on_ok` is set before the spawn and settled by **both** `Mutated` branches — only a *successful* cut clears the buffer, a failed paste keeps it. The early refusals (empty buffer / «Этот компьютер» / `busy` / everything already in this dir) return before any socket, which is what makes them unit-testable. A **cut** row is drawn dimmed with «вырезано» in its tooltip (`fs_is_cut`, full-path compare against `paths`) until the paste clears the buffer — Windows grays its source the same way |
| multi-select | `fs_select`/`fs_sel_names`/`fs_is_selected`/`fs_focus_row`/`fs_prune_sel`/`fs_clear_sel`/`fs_delete_rows`/`fs_spawn_batch` + `FsExplorer::{extra, anchor, confirm: Option<Vec<String>>, queue}` | Ctrl-click toggles a row (the clicked one becomes primary; un-selecting primary promotes the last added), Shift-click extends a range **from `anchor`** (plain/Ctrl click moves the anchor, Shift doesn't — otherwise two Shift-clicks would collapse the range), plain click collapses the set. The invariant is **set empty ⇔ `sel == None`**, so every existing `sel.is_some()` gate keeps working; `fs_sel_names` filters to rows actually visible in `view` (invisible rows can't be acted on). `confirm` became `Option<Vec<String>>`: Delete (key or button) arms the *whole set* first, second press deletes exactly what was armed; `fs_prune_sel` (called from `fs_rebuild_view`) drops vanished rows and clears a stale `confirm`. Bulk delete/paste runs through `queue: Vec<Request>` drained **one request per reply** in `fs_apply_reply` — no wire change, no second socket (`busy` holds one `Receiver`), and an error clears the queue rather than half-finishing. Row clicks are **deferred** past the `for e in &fs.view` loop (`click: Option<(idx, ctrl, shift)>`) because `fs_select` needs `&mut fs`; ПКМ handlers call `fs_focus_row` first, which also fixed the pre-existing bug where «Переименовать» on an unselected row renamed whatever `sel` happened to be. Ctrl+A selects the whole `view`. **Shift+↑/↓** extends the range instead of collapsing (`fs_sel_extend` steps from the *primary* row, not from the anchor — otherwise repeated Shift+↓ would bounce between anchor and tail; no selection = land on the edge, same as a plain arrow). Rename and «▲ Админ» are gated to **exactly one** selected row; «Свойства» covers the whole set (combined dialog, see the properties row) |

| rule | why it exists |
|---|---|
| `..` is rejected **as text, before** `canonicalize()` | canonicalization walks up from the nearest existing prefix, so a `..` peeled off along the way would survive into the result as plain text and the resulting path would not exist |
| the path must be absolute | `C:file` on Windows means "relative to the current directory of drive C", so two cores started from different CWDs would answer about different files — the same trap `/run` already documents |
| the longest existing prefix is canonicalized, missing components re-appended | `canonicalize()` needs an existing path; `mkdir -p` and "new file" create two new levels at once. A not-yet-existing component cannot be a symlink, so trusting it is safe |
| the **drive root** may be listed but not deleted or renamed | `Path::parent()` is `None` there; `remove_dir_all("C:\")` is one click away in the list and would stop only on a couple of protected system files |
| `A:` and `B:` are skipped when enumerating drives | on a machine without a floppy `GetFileAttributes` on those letters answers slowly and for nothing |
| files over 1 MiB and non-UTF-8 files are refused by `FsRead` | the shell keeps the text in memory and repaints it every frame |
| create and rename **refuse an occupied name** instead of replacing it | `fs::write` truncates an existing file and `fs::rename` replaces the target silently (std docs: "replacing the original file if `to` already exists"; on Win10 1607+ it matches Unix), so «＋ Файл» used to zero a file whose name was taken and rename used to destroy the victim. `FsCreate` uses `create_new(true)` — an atomic `AlreadyExists` — and `fs_rename` checks `dst.exists()`; `src == dst` is a deliberate no-op, not "occupied". `FsWrite` itself **still overwrites**: it is the SAVE path for the file already open in the editor |
| the GUI's `✕ Удалить` is **two clicks** | the jail is gone, so a single stray click on a selected row could remove a whole tree. The first click only arms `FsExplorer::confirm` and relabels the button; changing the selection disarms it. This is the GUI's rule, not the core's — `FsDelete` itself will happily delete any non-root path |
| double-click on a file | `fs_text_ext` decides: text extensions (txt/md/log/json/…; no-dot names and dotfiles too) open in the built-in editor, everything else goes to the OS handler via `fs_launch_external` → `app::sys_open`. No IPC there — the GUI writes `fs.status` itself |

`fs_pretty()` strips Windows' `\\?\` verbatim prefix for **display only** (the path bar would
otherwise read `\\?\C:\Users\...`); never compare against the pretty string.

Payload types (`FsEntry`/`FsListing`/`FsFile`) live in `ipc.rs`, not in `core.rs`, because the
shell deserializes them in `app.rs` — putting them anywhere else would break the "one source of
truth" rule the same file already states for the wire format. Note `FsListing.entries` arrives
**pre-sorted** (directories first, then case-insensitive name) and that order stays the default:
the GUI may re-sort only into its own `FsExplorer::view` (clicks on the column header), never by
rewriting `entries` or asking the core to re-sort.

Two wire-level details worth not "cleaning up":

- `FsEntry.mtime` **and every field added by the 2026-10-27 rework** (`attrs`, `label`, `dtype`,
  `free`, `total`, `fs_type`) are `#[serde(default)]`. The rule is older than those fields, and
  `vanguard_core.exe` **outlives** the shell — a not-yet-restarted old core simply omits them, and
  a hard requirement would break parsing of the whole listing instead of just one column.
  `ipc::tests::fs_entry_parses_wire_without_new_fields` is the regression test for exactly that.
- `FsListing.path` is the core's **canonical** answer and `fs_apply_reply` overwrites the GUI's
  own `fs.path` with it. That is why the breadcrumb bar always names what was really listed
  (register, junctions and doubled slashes get normalised there), and why a failed navigation
  leaves the previous path in place rather than a path nobody reached. The GUI never sets
  `fs.path` at click time for the same reason.

Smoke test: `%TEMP%\opencode\fs_smoke.ps1` (ASCII-only — PS 5.1 chokes on Cyrillic in a `.ps1`
here) starts a fresh `vanguard_core.exe` over 8.3 short paths, drives the six original requests
over raw TCP and parses both JSON levels of `Response::Ok`. It asserts behaviour, not message
text — the error strings are Russian, so substring matching on them is unreliable. **64 checks,
last run 2026-10-27, all passing** — virtual root listing drives, `mtime` **and `attrs`** carried,
drive rows carrying `total`/`free`/`fs_type`/`dtype`/`label`, `..`/relative/
blank rejected, drive-root delete and rename refused, `create_new` occupied-name guard, rename
refusing an occupied target with the victim intact, `FsWrite` still overwriting on the SAVE path,
`fs_copy` (file content carried, occupied target/missing parent/drive root/self-nesting refused,
recursive tree copy with the source intact), and no scratch files left behind. Two PS 5.1 traps it
encodes: every `.Count` goes through `@()`
(a *single* object reports `$null`, not `1`), and the path used for assertions is taken from the
core's own reply, because `$env:TEMP` is an **8.3 short name** in this environment
(`C:\Users\73B5~1\...`) while the core echoes the canonical long one.

## Windows-like surface — terminal, apps, devices, drivers, browser (added 2026-10-21)

Five steps that made the fake OS behave like Windows. Rust side is gated by `vg all`
(check + build + 52/52 smoke, green on 2026-10-27); the browser additionally needs
`pip install fastapi uvicorn` (already on this machine) and node only to rebuild `app.js`.

### Bare terminal commands (`src/core/shell.rs`)

`handle_command` runs three tiers in order: `/…` slash → `term_bare_command` → LLM. The bare
tier owns `VanguardShell::term_cwd` (per-shell string, `~` when unset) and `term_prompt()`
(`vanguard_root@kernel_sh:<cwd>#`). Traps:

- dispatch is on **`parts[0]` only**, no arity guard — "help me with X" runs `help` (see the
  Slash-commands note above);
- `echo` prints `trimmed[cmd.len()..]` — everything after the keyword, like cmd;
- the slow group `ipconfig|tasklist|systeminfo|ver|whoami|hostname` goes through
  `term_run_tool`: `fetch_add` on `bg_tasks`, a detached thread runs the **real** Windows
  tool (`ver` is `cmd /c ver` — it has no exe of its own) and streams stdout back as
  `AiEvent::Token`, the same contour as `/run`. Dropping that increment stalls the output
  until the next mouse move — the `bg_tasks` invariant in the IPC section applies here too;
- new `ShellAction`s: `ClearChat` (→ `clear_chat()`) and `OpenPath` (→ `open_target`, which
  also resolves installed apps).

### Applications — `apps/<id>/`, catalogue `store/` (`src/core/apps.rs`)

| piece | where | behavior |
|---|---|---|
| manifest | `apps/<id>/app.json` | `AppManifest { id, name, entry, icon, version, desc }` — installed-state lives in the same file |
| catalogue | `store/<id>/` (tracked) | install = recursive `copy_dir` store→apps; occupied target **refused**; uninstall = `remove_dir_all`, two-click GUI confirm |
| launch | `apps::launch_app` | entry by extension (py/bat/cmd/ps1/exe), detached spawn, returns the PID for the toast; `.cs`/`.csproj`/`.go`/`.java`/`.jar` сюда не входят — их компиляция идёт в ядре, см. ниже |
| guard | `apps::check_id` | rejects `..`/separators/drive-colon — a manifest id becomes a path component |

`apps/` is git-ignored: a fresh checkout shows «Установленные (0)» and the samples in
«Магазин» (`store/hello`, `store/clock` — Tkinter, so `python` must be on PATH; `store/hello_cs`
— WinForms на C#, собирается csc'ом при первом запуске; `store/hello_go` — консольный Go,
собирается `go build` при первом запуске; `store/hello_java` — Swing на Java, javac при первом
запуске; `store/http_go`/`scan_go`/`internet_go` — сетевые Go-примеры). Everything
goes through `app.rs::launch_installed_app` (Start-menu `DesktopIntent::LaunchApp`, the
«Все приложения» list, the «Запустить» button); `open_target` falls back to an app lookup, so
`start hello` works from the terminal too. The «Приложения» window (`WindowId::Apps`, 540×460)
is the one place that both installs and launches.

### C#-приложения и C#-мост запуска (added 2026-10-23)

**Приложения на C#.** `apps::is_cs()` узнаёт вход `.cs`/`.csproj`; такой запуск идёт не через
`apps::launch_app`, а запросом `Request::RunCsApp { dir, entry }` в ядро (секунды — кадр не
держим): ядро компилирует и стартует отдельным процессом, отвечает PID строкой; клиент держит
`bg_tasks` и пишет итог токеном в чат. Все три точки запуска («Пуск»/«Все приложения», окно
«Приложения», `start <id>`) сходятся в `app.rs::launch_app_soft` — свободной функции, её
нельзя сделать методом: окно «Приложения» зовёт её **изнутри замыкания**, где по методу
потребовался бы весь `&mut self` вместе с уже занятым `self.windows.apps` (тот же приём, что
`fs_*`). Возвращает `AppLaunch::Pid` либо `Pending` — «собираю» уже в чате, PID придёт токеном.

Компиляция по расширению (`core.rs::cs_build_and_run`):

| вход | чем | результат |
|---|---|---|
| `main.cs` | `csc.exe` .NET Framework (C# 5, есть на каждой Windows) | `%TEMP%\vanguard_cs_<папка>_<имя>.exe` — **не** рядом с исходником, иначе мусор в под git-трекинговом `store/` |
| `app.csproj` | `dotnet build -c Release` (нужен SDK в PATH) | `bin/Release/<TFM>/<имя>.exe`, находится glob'ом по имени проекта |

`dir` приходит относительным (`apps/<id>`): ядро резолвит его от своего CWD (общее правило
про два процесса); `..` и байты NUL отсекаются текстом, `entry` — только голый файл.

Три палки, проверенные руками 2026-10-23:

- **csc режет аргумент по `/`**: аргумент `tools/vlaunch.cs` он читает как неизвестную опцию
  `/vlaunch.cs` и ищет `vlaunch.cs` в корне. Всё, что уходит csc'у, — только через
  `Path::join` (в ядре `dir` к тому же нормализуется заменой `/`→`\`);
- **`Command::new` с голым именем exe не ищет в CWD**: Rust std снял текущий каталог из
  резолва exe ради безопасности — `launcher::ensure_helper` возвращает **абсолютный** путь,
  иначе при лежащем рядом файле приходит io-error «program not found»;
- **csc пишет диагностику в pipe OEM-кодовой страницей (cp866)**: CS-коды, пути и номера
  строк читаются, русские фразы компилятора приходят мусором. `encoding_rs` в дереве
  зависимостей нет, деп ради косметики не тянем — `output_tail` помечает это в док-строке.

`/codepage:65001` обязателен и в сборке хелпера, и в `csc_build`: без BOM UTF-8 читается как
cp1251 — та же ловушка, что у `.ps1` в PS 5.1. Флаг цели подбирается по исходнику: строка
`System.Windows.Forms` ⇒ `/target:winexe`, иначе `/target:exe` (иначе WinForms-окну
приложилась бы пустая консоль). Пример — `store/hello_cs` (иконка ▣): окно WinForms с
русским текстом, C# 5, SDK не нужен.

**C#-мост запуска** (`tools/vlaunch.cs` → `vanguard_launch.exe`; исходник **ASCII-only** — та
же дисциплина, что у `tools/*.ps1`; exe в `.gitignore`): ShellExecute, который здесь без
winapi-зависимостей не сделать — `runas` (UAC-диалог подтверждает сам пользователь), `aumid`
(`shell:AppsFolder\<AUMID>` — Калькулятор, `ms-settings:…`), `clsid` (`shell::{GUID}`), `shell`
(обычный запуск). Хелпер собирается csc'ом на месте при первом вызове и пересобирается, когда
исходник новее по mtime. Поверх:

- `Request::ShellExec { mode, target }` — белый список режимов в ядре (`shell_exec`), ответ —
  `pid=…` хелпера или хвост ошибки. Терминальный `runas <exe>` (`ShellAction::Elevate`) идёт
  фоном через этот же запрос (`app.rs::shell_exec_bg`: `bg_tasks` + токен — на UAC ответ может
  ждать минутами). Если `runas` дошёл до ядра по `Request::Shell`, ядро выполняет его само —
  обхода через оболочку не требуется;
- `start aumid:<AUMID>` / `start clsid:<GUID>` — те же префиксы прямо в `open_target`;
- окно «Файлы»: кнопка «▲ Админ» для exe/bat/cmd/ps1/py (аналог «ПКМ → Запуск от имени
  администратора»); ответ попадает в статус окна через `FsKind::Status`/`FsReply::Status` —
  без перечитывания списка.

AI-генерацию C# **не добавляли**: `CreateScript` по-прежнему python/rust/bash, четвёртый
`action_type` — лишний риск для протокола (см. предупреждение про `generate_system_prompt`).
`apps/` по-прежнему наполняется руками или извне.

### Go-приложения (added 2026-10-23)

**Вход `.go`.** `apps::is_go()` узнаёт файл `.go`; запуск — не через `launch_app`, а запросом
`Request::RunGoApp { dir, entry }` в ядро, **та же кухня, что у C#** (секунды, `bg_tasks`,
итог токеном в чат). В `launch_app_soft` ветки C#/Go сходятся в пару `(req, tag)` («C#»/«GO» —
общие строки «собираю» и «FAILED» уже не расползутся); `launch_app` держит defensive-арму
`is_go` с понятной ошибкой на случай, если её кто-то обойдёт.

Компиляция (`core.rs::go_build_and_run`) — общий с C# каркас: `app_src()` (guards: `..`/NUL
текстом до проверок на диске, `/`→`\`, корень от CWD ядра, файл входа существует) и
`spawn_built()` (отдельный процесс, stdin/stderr null — консоль выделяется сама). Сборка:

`go build -o %TEMP%\vanguard_go_<папка>_<имя>.exe <file.go>` — **без go.mod**: однофайловый
вход собирается в command-line-files режиме; результат в `%TEMP%`, как у csc (`store/` под git,
мусор там остался бы виден в `git status`).

Установка SDK на этой машине: winget-пакет `GoLang.Go` — только machine-MSI (UAC из фона
невозможен) → **portable zip** `https://dl.google.com/go/go1.27.0.windows-amd64.zip` в
`%LOCALAPPDATA%\Programs\Go`, PATH User += `<каталог>\bin`. Две ловушки: размер архива ровно
**78 924 880 байт (75.2 МБ)** — «обрезки на 75 МБ» не было, неверны были пороги проверки
(три «неудачных» скачивания добывали полный файл); и архив отдаёт **вложенный `go\`** —
содержимое поднимается на уровень выше, иначе `bin\go.exe` не там, куда указал PATH.

**`go_tool()` — ловушка старого PATH** (замерено живым тестом 2026-10-23): ядро,
унаследовавшее окружение сессии, запущенной до установки Go, отвечает io-error
«program not found». Фолбэк-кандидаты, как у `csc_build`: PATH →
`%LOCALAPPDATA%\Programs\Go\bin\go.exe` → `C:\Go\bin\go.exe`.

Пример — `store/hello_go` (иконка ●): печатает три строки и засыпает на 10 секунд — stdin
закрыт (`Stdio::null`), Enter в консоли процесса не работает, таймер честнее. AI-генерацию Go
**не добавляли** — та же причина, что и у C#: `CreateScript` по-прежнему python/rust/bash.

### Java-приложения (added 2026-10-25)

**Вход `.java`/`.jar`.** `apps::is_java()` → `Request::RunJavaApp { dir, entry }` → ядро
`java_build_and_run` — зеркало Go-контура (`app_src` → собрать → отдельный процесс). `.jar` не
собирается вовсе: `java -jar <файл>` сразу (готовый артефакт, проверен только guard'ами —
живого jar-образца нет). AI-генерацию Java, как и C#/Go, **не добавляли**.

Компиляция (`core.rs::java_build`) — `javac -encoding UTF-8 -d %TEMP%\vanguard_java_<папка>_<имя>
<файл>`; каталог классов перед сборкой вычищается (`remove_dir_all` — иначе переименованный
класс прошлой версии лежал бы в classpath молча). Ловушки:

- **нужен JDK, не JRE** — в JRE нет javac; `jdk_tool()` (кандидаты: PATH → `JAVA_HOME\bin` →
  Oracle javapath → `Program Files\Java\*\bin` → `%USERPROFILE%\.jdks\*\bin` под IntelliJ)
  ищет и `java.exe`/`javaw.exe`, и `javac.exe`, JRE отсекается сам отсутствием javac;
- `-encoding UTF-8` обязателен на JDK < 18 (дефолт — codepage системы, RU = cp1251); на 18+
  (JEP 400) уже UTF-8, но флаг безвреден — та же ловушка кодировки, что `/codepage:65001` у csc;
- **имя файла = имя public class** (правило Java): после сборки проверяется наличие
  `<stem>.class` — файл с `package` ушёл бы в подкаталог, и ошибка вместо молчаливого
  зависшего запуска;
- запуск через **`javaw.exe`** (fallback `java.exe`): stdout/stderr в `Stdio::null`, пустая
  консоль `java.exe` рядом с GUI — только шум;
- JVM стартует ~0.5–1 с → запрос идёт в ядро под `bg_tasks`, как C#/Go; PID строкой, ошибки —
  хвост javac.

Пример — `store/hello_java` (◈): Swing-окно с кнопкой «Закрыть» (`System.exit` — иначе JVM
осиротеет: EDT живёт сам по себе после закрытия фрейма), GUI поднимается на EDT через
`SwingUtilities.invokeLater`. Замер живьём 2026-10-25: `Main.class` в `%TEMP%`, процесс javaw
жив, PID возвращён.

Образцы в `store/` (2026-10-25, только stdlib, без go.mod, `go vet` чистый):

- `store/http_go` (▤) — HTTP-сервер `net/http` на 127.0.0.1:8080, каждый запрос печатается
  в консоль с меткой времени; живёт, пока открыто окно (закрытие окна = стоп, stdin закрыт);
  ошибка слушателя (порт занят) тоже уходит в консоль — иначе «не работает» было бы нечем
  объяснить. Замер живьём: `GET /ping` → 200 `{ "response": "pong" }`;
- `store/scan_go` (▦ —◉ занята глифом Матрицы) — TCP-сканер: worker pool из 200 горутин
  обходит 127.0.0.1:1-65535 (дозвон 300 мс; localhost отвечает мгновенным «refused»), плюс
  внешние 1.1.1.1:443 и 8.8.8.8:53. Замер живьём: 43 открытых порта за 1.9 с, оба узла
  «ОТКРЫТ». Порядок горутин произвольный — результат сортируется; окно держится ещё 10 с
  таймером, иначе консоль исчезла бы вместе с последней строкой;
- `store/internet_go` (◍) — HTTP-клиент **наружу**: три узла, первый по голому IP
  (`https://1.1.1.1`, без DNS — чтобы развести «интернета нет» и «DNS не работает»;
  у Cloudflare сертификат включает IP в SAN), второй — классический HTTP-пробник NCSI
  `msftconnecttest.com` (HTTPS туда не годится: сертификат Akamai хост не покрывает),
  далее DNS-резолв `www.google.com` и публичный
  IP через api.ipify — единственная цифра, недостижимая без работающего соединения. Итог
  словами: «ЕСТЬ» / «НЕТ» / «линия есть, DNS не работает». Замер живьём 2026-10-25: все три
  узла ОК, IP получен.

### Device Manager + virtual drivers («Устройства», `WindowId::Devices`)

- `Request::HwDevices` → `core.rs::hw_devices()` runs `Get-PnPDevice` with `[string]`
  projections and `[Console]::OutputEncoding = UTF8`, returning `DeviceView { devices,
  drivers }`. Cold ≈ 3.8 s for ~503 devices — the reason every call is background:
  `devices_call`/`devices_drain` in `app.rs`, `fetch_add` on `bg_tasks`, drained
  **unconditionally in `update()`** right after `fs_drain()` (same invariant as the file
  explorer: a window closing mid-flight must not strand a reply).
- `drivers/<id>/driver.json` = `VirtualDriver { id, name, class, desc, enabled }` — the
  manifest doubles as the persisted state. Enabled ones are merged into the PnP tree as
  `DeviceEntry { virtual_dev: true, status: "OK", instance: "VIRTUAL\…\0" }`; samples:
  `vanguard_audio`, `thermal_sensor` (enabled), `quantum_storage` (disabled).
- `Request::SetDriver { id, enabled }` (id checked **before** any path join) rewrites the
  manifest and answers with the fresh `DeviceView`. It feels instant (≈10 ms) because of
  `core.rs::PS_CACHE` — a `static Mutex` holding the last `Get-PnPDevice` JSON for 60 s:
  `SetDriver` and every window render read `ps_cached`, only «Обновить» goes through
  `ps_fresh`, which also repopulates the cache. `view_json` (merge + sort) runs per read —
  cheap, and it always reflects the new toggles.
- Status colour is 3-state: `OK` green, `UNKNOWN` **or empty** gray (PnP honestly reports
  working HID as Unknown — do not "fix" those to green), anything else red.
- PS5.1 trap: `Get-Content` displays BOM-less UTF-8 `driver.json` as cp1251 — display only,
  the file stays byte-clean (`git diff -- drivers/` empty). Assert with
  `[IO.File]::ReadAllText(..., [Text.Encoding]::UTF8)`, never with console output.

### Сеть — окно, индикатор, графики, действия, диагностика («Сеть», `WindowId::Networks`, added 2026-10-23, расширено 2026-10-25)

- `Request::NetStatus` → `NetView { adapters, wifi, wifi_hw }` (грузовые типы в `ipc.rs`,
  как у `Fs*`/`Hw*`). `core.rs::net_status()` — **один** PowerShell-скрипт: `Get-NetAdapter` +
  `Get-NetIPConfiguration`, слияние по имени интерфейса (хэш `$cfg[InterfaceAlias]` — у
  адаптера без конфига `$c` = `$null`, поля просто придут пустыми), `wifi_hw` по
  `Get-NetAdapter -IncludeHidden` + regex `Wireless|Wi-Fi|802.11|WLAN` (Name/Description),
  сырой netsh → `wifi_text`. **Кэша нет** — в отличие от драйверов (`PS_CACHE` 60 с): сетевые
  состояния меняются чаще, а опрос и так идёт только по запросу.
- `parse_wifi()` — locale-устойчив: ключ `SSID` не переводится ни в одной локали, а сигнал —
  строка, чьё значение после двоеточия кончается на `%` («Signal : 87%» = «Сигнал : 87%»).
  На «английские» слова полагаться нельзя: вывод netsh на этой машине EN, тексты ошибок
  PowerShell — RU. Шапка отбрасывается тем, что `last_mut()` ещё нет; пустой SSID = скрытая
  сеть, имя подставляет GUI.
- GUI (`app.rs`): `draw_networks_window`/`net_call`/`net_drain` — devices-паттерн дословно
  (канал на задачу, `bg_tasks` берётся в call и снимается **в drain**, drain безусловный в
  `update()`). Авто-опрос при первом открытии по условию `net_status.is_empty() &&
  net_pending.is_none()` — статус заполняется и успехом, и ошибкой, цикла не бывает;
  `want_call` откладывается до конца `show()`, как у devices. Глиф `◆` (U+25C6 — «◉» занята
  Матрицей, «◎» — иконкой браузера), окно «Network & Internet» 560×560 (место занял блок
  диагностики под адаптерами).
- Индикатор в трее: `net_online: Arc<AtomicBool>` — пробник TCP `1.1.1.1:443` с fallback
  `8.8.8.8:443` (**без DNS** — резолвер самая частая точка отказа; два адреса подряд, если
  первый перехвачен провайдером), таймаут 1.5 с, интервал 5 с, свой поток в `new()` рядом с
  пробником бэкенда (в `update()` его держать нельзя — кадр держал бы сеть). Точка слева от
  backend-точки (центр `rx - 16.0`), hover — состояние, клик —
  `DesktopIntent::OpenWindow(WindowId::Networks)`.
- **Честность на этой машине**: Wi-Fi-аппаратуры в PnP нет вообще — `netsh` отвечает «There is
  no wireless interface on the system», а `Get-NetAdapter -IncludeHidden` (17 адаптеров) не
  содержит ни одного Wireless/Wi-Fi → `wifi_hw=false` → окно показывает «Wi-Fi-аппаратура не
  найдена». В `Win32_NetworkAdapter` TP-Link USB и «Microsoft Wi-Fi Direct Virtual Adapter» ×2
  значатся пустыми призраками (PNPDeviceID пуст) — им верить нельзя, они и создали в прошлый
  раз ложное впечатление, что Wi-Fi есть.
- Сетка «Пуска» с 13 окнами не ломается: было 12 плиток = 3 ряда + браузер = 4, стало 13 =
  4 ряда + браузер = 5 (`GRID_ROWS=5`, `rest` saturating — строка меньше пяти уже не бывает,
  а запас есть; высота списка «Все приложения» считается от того же `GRID_ROWS`, так что
  поисковая высота всегда равна высоте пин-сетки).

**Графики трафика (2026-10-25, коммит `f5afde3`).** Телеметрия (`core/telemetry.rs`)
расширена: daemon держит sysinfo `Networks` (IP Helper API, микросекунды на тик, без
PowerShell) и считает байт/с как дельту `total_received()/total_transmitted()` за
**фактический** интервал тика (`dt` по `Instant`, floor 1 мс); счётчик, «перепрыгнувший
назад» при переподключении, гасится `saturating_sub`. В `SystemMetrics` добавлены
`net_rates: Vec<NetRate>` (список переписывается целиком, сортировка по имени) и
`tick: u64`. GUI-ловушки:

- **одна точка графика за тик, а не за кадр**: окно сверяет `metrics.tick` с последним
  увиденным (`net_hist_tick`) — 60 FPS растянули бы хвост и исказили шкалу;
- хвост 180 точек (~90 с), две painter-линии в стиле CPU Монитора (egui 0.28 без
  egui::plot), RX зелёный/`↓`, TX синий/`↑`, пол шкалы 64 КБ/с — без него «тишина»
  дёргала бы линию от фоновых пакетов;
- скорости матчатся с `Get-NetAdapter` **по имени регистронезависимо**: probe-тест
  `probe_nets` (`#[ignore]`, `cargo test --lib probe_nets -- --ignored --nocapture`)
  подтвердил, что sysinfo отдаёт те же дружественные имена; не совпало — строка просто
  пустая (честнее лжи);
- sysinfo 0.30: `Networks::refresh()` **без аргументов**, `NetworkData::speed()` **нет**.

**Действия над адаптерами (2026-10-25, коммит `98e6cc8`).** `Request::SetAdapter { name,
enable }` → ядро `set_adapter()` строит `Enable/Disable-NetAdapter -Name '...' -Confirm:$false`
(имя в одинарных кавычках, `'` удваивается — инъекция отсекается кавычками) и зовёт
`launcher::run(&["runas", "powershell.exe", "-NoProfile", "-NonInteractive", "-Command",
&cmd])` — **`vlaunch.cs` не менялся**, он уже умеет `runas <file> [args]` (хвост склеивается
в lpParameters; `-Command` последним параметром powershell.exe — всё после него = текст
команды). Ответ моста = «запрос отправлен»; реально состояние видно только свежим
`NetStatus`. Кнопки «⊘ Откл.»/«● Вкл.» в строке адресов адаптера, отдельный канал
`net_act_pending` (UAC может ждать минутами — канал не должен блокировать опрос). Живой
тест 2026-10-25: guard пустого имени → «кривое имя адаптера»; TAP-адаптер «Ethernet 2»
Disabled после UAC №1 → Disconnected после UAC №2.

**Диагностика (2026-10-25, коммит `add7b8e`).** Ping/трассировка/DNS — **локально из шелла**
(без IPC, прецедент `term_run_tool`): `app.rs::net_diag(kind, target)` → фоновый поток →
`net_drain_diag()` (третий безусловный дренаж, тот же контур `bg_tasks`, что fs/devices/net).
Инструментам не нужны права, поэтому IPC тут не при чём. Две ловушки, обе обойдены:

- русская Windows пишет вывод cp866 → `from_utf8_lossy` дал бы мусор в окне (терпимо в
  терминале, недопустимо в окне); чинится обёрткой `cmd /C "chcp 65001 >nul & <tool> …"`
  и чтением только stdout;
- цель подставляется в командную строку → жёсткий charset-белый список
  `[A-Za-z0-9.:-_]` + длина ≤ 200, команды ограничены зашитыми флагами
  (`ping -n 4 -w 1000`, `tracert -d -w 1000 -h 8`, `nslookup <github.com>`), статус процесса
  **не** проверяется (таймаут ping — валидный результат). Вывод — хвост 24 непустых строк
  (tracert длиннее окна, первые строки — заголовок). Шлюз по эвристике «Up + gw + dns» →
  «Up + gw» → первый токен из списка через запятую. Кнопки: Ping шлюза / Ping 1.1.1.1 /
  Tracert шлюза / DNS.

В окне теперь **четыре** независимых дренажа — `net_drain_status`/`net_drain_act`/
`net_drain_diag` (плюс старые fs/devices): каждый снимает `bg_tasks` только в своём drain,
все вызываются из `update()` безусловно.

### Browser stage 1 — `browser/` (not a WindowId)

| piece | behavior |
|---|---|
| `browser/server.py` | FastAPI bound **only to 127.0.0.1:8787**: serves `static/`, `POST /api/proxy` (server-side fetch → regex reader: title/text/links, 2 MB and 15 s limits), and the core bridge `/api/os/hardware\|devices\|apps` + `POST /api/os/shell\|driver` — `core_call()` speaks the raw IPC protocol over TCP 7331 and reads until `kind` ok/err (the same stop rule as `ipc_client`, reimplemented in Python) |
| frontend | `browser/src/main.ts` → `npx esbuild src/main.ts --bundle --outfile=static/app.js --format=iife --target=es2020`; `static/app.js` (≈6 KB) is committed — **rebuild it after editing the .ts** |
| Rust side | `IconAction::OpenBrowser`/`DesktopIntent::OpenBrowser` (both match sites), desktop icon glyph `◎` (U+25CE), Start pinned tile + «Все приложения» row — both search-filter aware, and the tile counts into `used` so the menu height stays stable |
| spawn | `app.rs::browser_open` → background thread (`bg_tasks` + `AiEvent::Token` log, the `/run` contour): `browser_port_open()` (150 ms `TcpStream::connect_timeout`) → spawn `python browser/server.py` with null stdio **only if the port is closed** → poll ≤ 5 s → `sys_open(BROWSER_URL)`. The server outlives the shell, so the next click reuses the running one |

Pages are fetched **by the server**, never by the frontend — no CORS, and the listener never
binds anything but loopback. CWD must be the repo root when the shell spawns the server (the
`.py` path is relative, same rule as `/run`); `server.py` itself resolves everything through
`__file__`. Stage 2 (WebView2 embedding) is not started.

The address bar feeds `/api/proxy` raw text, so two fixes live in `proxy()` (2026-10-25) and are
easy to regress: **scheme defaulting is host-aware** — `localhost`/`127.*`/private IP-literals get
`http://` (a local service has no TLS, and `https://` to it fails `SSL: WRONG_VERSION_NUMBER`),
everything else gets `https://`; and a **`socket.gaierror` maps to a readable Russian message**
(«хост «X» не найден») instead of the raw `[Errno 11001] getaddrinfo failed`, since a typo or a
non-domain in the address bar is the common case. The host shown comes from the **pre-normalized**
URL — after `normalize_url` a Cyrillic host is punycode (`xn--…`).

## «Кофис» — окна «Таблица» и «Документ» (added 2026-10-25)

Замена Office на Rust, этапы отдельными коммитами: «Таблица» (`3c45a63`) /
«Документ» (`635b9e3`) / «Презентация» (не начат).
Читает и пишет настоящие `.xlsx` (calamine + rust_xlsxwriter) и `.csv` (свой RFC4180-парсер);
сетка с формулами — движок `src/core/formula.rs` (lib) с **первыми юнит-тестами проекта**.
`cargo test --lib` = **29 passed / 1 ignored** (16 формульных + 13 документных).

| piece | where | behavior |
|---|---|---|
| движок формул | `src/core/formula.rs` | `Sheet::{new,set,raw,value,cells}`, ленивая пересчётная кэш; `classify` → `CellInput::{Formula,Number,Text,Empty}`; `col_name`/`cell_name`; русские ошибки `EvalError::as_str` |
| окно | `src/app/sheets.rs` (дочерний модуль `app`) | `Sheets` (лист, выделение, бар формулы, путь, статус), `sheets_ui`/`sheets_keys`, файловый блок; `impl VanguardOSApp::draw_sheets_window` |
| регистрация | `src/ui_window.rs` | `WindowId::Sheets` во всех 8 местах, глиф `▤`, 880×640 |
| стол | `src/desktop.rs` | иконки Кофиса после «Файлов»; `GRID_ROWS` 3→5 (14 окон = 4 ряда + браузер = 5) |
| зависимости | `Cargo.toml` | `calamine` (чтение xlsx), `rust_xlsxwriter` (запись), `egui_extras` (TableBuilder), `encoding_rs` (cp1251/BOM) |

Геометрия: `MIN_COLS=12` (A..L: 46+12·64=814 влезает в 880 без h-scroll), `MAX_COLS=64`,
`MAX_ROWS=5000`, `COL_W=64`, `HDR_W=46`, `ROW_H=22`, `HDR_H=24`, лимит файла 8 МиБ.
`cols` растёт при загрузке (clamp MIN..MAX), строки виртуализированы `body.rows`.

**Клавиши и фокус** (всё задокументировано в шапке `sheets.rs`, коротко):

- `sheets_keys` гейтится на `!ctx.wants_keyboard_input()` **и** курсор над окном (у egui нет
  «активного окна»); Enter **не** обрабатывается — его ещё в начале `update()` перехватывает
  хоткей стола (фокус терминала), а в баре Enter снимает сам TextEdit → коммит+вниз,
  Tab → коммит+вправо, Esc → отмена.
- Фокус/курсор бара запрашиваются **после** show() TextEdit (`load_state`/`store` паттерном
  `walk_history`, id ровно `egui::Id::new("sheets_bar")`) — иначе double-insert в том же кадре.
- Клик по ячейке ловится **Response'ом `row.col()`** (таблица `sense(click)`); свой `interact`
  внутри ячейки не создаём — порядок регистрации решал бы арбитраж hover/click. Клик явно
  зовёт `memory.stop_text_input()` — по некликабельному виджету фокус egui сам не снимает.
- `draw_sheets_window` в `update()` строго **после** `draw_terminal_window` — иначе
  `focus_input_pending` терминала применился бы после проверки клавиш сетки.

**Файлы синхронно из оболочки** — задокументированное отклонение от паттерна «Файлы»: крейты
живут в этом процессе, IPC тут только лишний круг; читается только по клику (не каждый кадр),
лимит 8 МиБ.

**Чтение/запись:**

- calamine: `Range::cells()` даёт координаты **относительно** start() диапазона — абсолют =
  `start()` каждого диапазона отдельно (значения и формулы — диапазоны разного размера,
  сравнивать их старты нельзя); формулы приходят **без `=`** → prepend; `Data::Empty` → "", ошибки
  и даты → `Display` (`other.to_string()`), `Float` → `fmt_num`.
- CSV: sniff `;`/`,`/`таб` с приоритетом `;` (русский Excel); декод BOM UTF-8/UTF-16LE/BE →
  UTF-8 → cp1251 (`encoding_rs`); сохранение — только фактический прямоугольник `used_rect()`,
  UTF-8 BOM, CRLF, `;`, кавычки экранируются; **значения, не формулы** — как «CSV» в самом Excel.
- XLSX: `classify` → `write_formula`/`write_number`/`write_string`; `excel_formula()` переводит
  `;`→`,` вне кавычек (в файле Excel хранит запятую). **Ловушка rust_xlsxwriter**: `RowNum = u32`,
  `ColNum = u16` — типы асимметричны; `String` в `write_formula` не заходит, нужен
  `Formula::new(...)`.
- Известное упрощение модели (в док-строке `sheets.rs`): текстовые ячейки, похожие на числа,
  при загрузке становятся числами; даты — текстом. Честное упрощение, не баг.

### Этап 2 «Документ» (`635b9e3`) — замена Word

Хранение — markdown-подмножество: `#`/`##`/`### ` (без пробела после решёток — не заголовок),
`**bold**`, `*italic*`, `\n` = абзац; уровни >3 ужимаются до 3 при чтении. Движок в lib —
тесты round-trip гоняются `cargo test --lib` без GUI.

| piece | where | behavior |
|---|---|---|
| движок документов | `src/core/doc.rs` (lib) | `parse_inline`/`parse_line` (маркеры → `Span`), `docx_to_text` (quick-xml по `word/document.xml` внутри ZIP), `text_to_docx` (собирает ZIP через crate `zip`, `Write + Seek` → тестируется в `Cursor` без файлов), файловые обёртки `read_document`/`write_document` (выбор формата по расширению), лимит `MAX_DOC_BYTES` = 8 МиБ |
| окно | `src/app/document.rs` (дочерний модуль `app`) | `Document` (текст, путь, статус, выделение, `cursor_fix`); один `TextEdit::multiline` + кастомный `layouter` (`doc_layout_job` собирает `LayoutJob` с секциями); кнопки Ж/К/З1-З3 работают по выделению прошлого кадра |
| регистрация | `src/ui_window.rs` | `WindowId::Document` во всех 8 местах, глиф `¶` (U+00B6, pilcrow), 820×620 |
| шрифт | `app.rs` (fonts-блок) | семейство `FontFamily::Name("strong")` — egui 0.28 не имеет `TextFormat::bold` (только `italics`), жирность идёт отдельной гарнитурой |
| зависимости | `Cargo.toml` | `zip = { version = "9.1", default-features = false, features = ["deflate"] }` + `quick-xml = "0.42"` — оба уже в дереве у calamine/rust_xlsxwriter |

**Инвариант галеи**: `doc_layout_job` обязан воспроизводить исходный текст байт-в-байт,
включая маркеры (те просто рисуются другим форматом) — egui считает позиции курсора по
символам галеи, съеденный `**` поехал бы курсором на два символа в каждой строке с жирным.

Ловушки, найденные при написании:

- **quick-xml 0.42 отдаёт сущности отдельным событием**: `&amp;`/`&#65;` — это
  `Event::GeneralRef`, не `Event::Text`; проглоченное молча теряло бы все `<`, `&`, кавычки
  чужого документа. Своя `decode_entity` разбирает `amp/lt/gt/quot/apos` и числовые `#`/`#x`,
  неизвестная сущность возвращается как есть.
- `<w:br>`/`<w:tab>` стоят внутри `<w:r>`, но **вне** `<w:t>` — писать в `run_text` напрямую,
  минуя проверку `in_text`. Самозакрывающийся `<w:p/>` приходит как `Event::Empty` (без
  закрывающего `</w:p>`) — обрабатывается как пара `start_p`+`end_p`; финальный `end_p` на
  Eof гейтится флагом `in_p`, иначе round-trip получает лишний `\n` в конце.
- Читать маркеры накоплением **владельческих спанов** с слиянием одинакового формата, а не
  стримингово «открыть/закрыть по мере чтения»: закрытие в конце каждого run'а даёт
  `**жирный и **` вместо `**жирный** и `. Маркеры ставятся в `end_p`.
- Заголовок пишется **и** `w:pStyle` (`Heading1..3` — по нему Word строит навигатор), **и**
  `w:outlineLvl` (уровень − 1) — читается по обоим признакам; кегль — прямым форматированием
  `w:sz` в rPr каждого run'а (styles.xml в пакете нет). `w:b` без атрибута = ВКЛ,
  `w:val="0"` = выкл.
- **egui 0.28 `TextFormat` не имеет `bold`** (только `italics`) → жирность через
  `FontFamily::Name("strong")`, регистрируемого в fonts-блоке `app.rs` с фолбэком
  (`segoeuib.ttf` → `segoe` → `Ubuntu-Light`). Непривязанный `Name` **падает**
  (epaint/fonts.rs:633), так что семейство собирается всегда, даже без жирного шрифта.
  В epaint 0.28 `FontFamily::Name` — `Arc<str>`, а не `Cow`.
- `cursor_range` отдаёт char-индексы (`as_sorted_char_range`), а срезы текста — байтовые:
  для кириллицы (2 байта на символ) нужны `char_to_byte`/`byte_to_char`; кнопки читают
  выделение **прошлого** кадра (TextEdit ещё не отрисован в кадре клика), а курсор возвращает
  `cursor_fix` через `TextEdit::load_state`/`store` **после** show() — иначе double-insert.
- `TextEdit` сам не скроллится, высота его галеи = высота всего текста: текст лежит в
  `ScrollArea::vertical` с `max_height` от числа строк. Синхронное чтение файлов из оболочки
  (как у «Таблицы») — движок docx живёт в этом процессе, IPC был бы лишним кругом.

## Self-finetune loop — Neural Trainer window (added 2026-10-12)

The app can fine-tune its own model on its own dialogues. The honest loop (not model collapse):

| piece | where | behavior |
|---|---|---|
| dataset | `src/core/shell.rs::log_dialogue_line` | appends every user/assistant reply to `vanguard_dialogues.jsonl`; `count_dialogue_lines()` feeds the window's counter |
| window | `WindowId::Trainer`, `app.rs::draw_trainer_window` | editable HF model id, dialogue count, start button; refuses while `is_ai_streaming` (training unloads Ollama out of VRAM) |
| runner | `app.rs::start_trainer` | spawns `python trainer/vanguard_train.py --hf-model <HF>` on a detached thread; stdout → `AiEvent::Token` with `T: ` prefix, holds `bg_tasks`, guard flag `trainer_running` |
| training | `trainer/vanguard_train.py` | 4-bit NF4 + LoRA r=16, loss masked to the answer only, **holdout = last 10% of pairs** printed at the end; adapter saved to `trainer/runs/lora_<time>/` (git-ignored), base model never modified; refuses below 10 pairs |

Traps that will bite you:

- **`pip install torch` from PyPI is CPU-only on Windows** — QLoRA then refuses to start. Install
  `pip install --index-url https://download.pytorch.org/whl/cu126 --force-reinstall torch`
  (driver 560.94 = CUDA 12.6; `torch.cuda.is_available()` must print True).
- **HF model id ≠ Ollama tag**: the window defaults to `Qwen/Qwen3.5-9B` (env override
  `VANGUARD_TRAIN_HF_MODEL`). A 9B 4-bit load is ~5.6 GB + LoRA ≈ 8 GB — that only fits because
  the script first calls Ollama `/api/generate keep_alive:0` to evict the resident model. Ollama
  answering AI queries during training will fail with a VRAM error — expected.
- **Guard the holdout loss**: `summary.json` next to the adapter carries train/holdout loss. If
  holdout did not improve vs the baseline, the adapter learned noise — do not merge it into GGUF.
- A 9B HF download is ~18 GB the first time; the smoke test
  `--hf-model Qwen/Qwen2.5-0.5B-Instruct --steps 3` runs in minutes and validates the whole chain
  (verified end-to-end 2026-10-12: LoRA attached 8.8M/502M params, 3 steps ≈ 3.5 s, adapter +
  `summary.json` written, holdout loss computed).
- transformers 5.19 **removed `warmup_ratio`** from `TrainingArguments` — only `warmup_steps`
  exists; `torch_dtype` is deprecated in favor of `dtype`. The script uses the new names.

## `src/optimize_project.py` — AI refactoring, now compile-gated (rewritten 2026-10-11)

The old script POSTed each `src/*.rs` file to local Ollama (`localhost:11434`, `qwen2.5-coder:32b`)
and **overwrote the source in place** with unverified output — that is the origin of `src/*.rs.bak`
(.bak copies exist only for `main.rs`, `executor.rs`, `telemetry.rs`; there is no `app.rs.bak`, and
none of them is a real safety net). The rewrite keeps the idea and removes the hazard:

| aspect | behavior |
|---|---|
| model/endpoint | same `VANGUARD_AI_*` env as the app; default `qwen3.5:9b`, `reasoning_effort: none` (thinking off); `--model/--url/--think` override |
| write gate | the candidate goes through `cargo check`; on failure the source is restored from a backup in a temp dir — **no `.bak` files appear in the repo anymore** |
| `--dry-run` | prints a unified diff to stdout, touches nothing |
| tasks | `--task cleanup|unwrap|docs`: narrow mechanical rewrites, not "optimize memory and algorithms" |
| throughput | prints measured tokens/s per file; warns when the model string says >11 GB params (32b = ~6 tok/s against the 12 GB 3080 Ti) |
| scope | positional file args, default every `src/*.rs`; paths resolve against the repo root, so any cwd works |

Verified end-to-end 2026-10-11 with the daemon up: `--task docs --dry-run src/telemetry.rs`
produced a docs-only diff (978 tokens / 20 s) with clean fence extraction; with the daemon down
the target file stayed byte-identical.

`cargo check` proves compilation only — the script says so in its own output. There are no tests
here to catch a behavior change, so review `git diff` before committing anything it applied.

## Local neural network — offline fallback (`src/core/nn.rs`, added 2026-10-28)

Чтобы чат жил без внешнего Ollama, в проект встроена **собственная локальная нейросеть** —
символьная рекуррентная модель (Elman RNN) на **чистом Rust, без единой новой зависимости**
(crates.io в этом окружении отдаёт 403, `winapi`/`windows-sys` нет в кэше — см. раздел зависимостей).
Это не заглушка: в `nn.rs` — настоящий прямой проход, softmax, кросс-энтропия и обучение
обратным распространением по времени (BPTT) с клиппингом градиента. 9 юнит-тестов живут в
`cargo test --lib core::nn` (входят в общие 45 passed / 1 ignored).

**Зачем.** Весь ИИ-конвейер держится на внешнем Ollama по HTTP (`spawn_ai_request`). Если демон
не запущен — раньше чат мертв («Сетевой сбой шины ИИ»). Теперь при недоступном бэкенде ответ
генерируется **в процессе**, тем же потоком `AiEvent::Delta`, так что UI не отличает источник.
Это **осознанное упрощение**, а не замена 6.6-гигабайтной qwen: сюда не переносятся
`reasoning_effort` и JSON-протокол `VanguardAction`. Честная природа модели ниже.

| piece | where | behavior |
|---|---|---|
| модель | `core::nn::CharRnn` | эмбеддинг (`EMBED=16`) → скрытый слой `tanh` (`HIDDEN=48`) → softmax; плоские `Vec<f32>` (не `Vec<Vec<_>>`) ради непрерывной памяти в BPTT-цикле; Xavier-инициализация |
| обучение | `core::nn::NnModel::train` | **усечённое BPTT** окнами `BPTT_WINDOW=24` (полный проход — O(N·H²) и взрывается на живом журнале); корпус обрезается до `MAX_CORPUS_CHARS=4096` (хвост = свежие реплики); SGD + клиппинг `MAX_GRAD` |
| корпус | `core::nn::corpus` | собственный журнал `vanguard_dialogues.jsonl` (+ заметки), пересобранный в расшифровку `user:/assistant:`; пустой корпус = чистый чекаут = фолбэк честно отказывает |
| веса на диске | `vanguard_nn.json` | JSON (`serde_json`, уже в дереве); артефакт, в `.gitignore`; в чистом чекауте обучается заново при первом офлайн-ответе |
| кэш в памяти | `static NN_CACHE: Mutex<Option<NnModel>>` | `Mutex` (не `OnceLock`), потому что `/nn train` переобучает на лету; модель клонируется наружу, чтобы генерация не держала блокировку |
| фолбэк | `ai_core::nn_offline_fallback` | вызывается из **обоих** error-путей `spawn_ai_request`: транспортная ошибка (`Err(e)`) **и** не-2xx (бэкенд ответил, но с ошибкой — например, модель выгружена по таймауту). Шлёт предупреждение токеном, затем слово-за-словом `Delta`, итог — `ExecuteAction(TextResponse)` (попадает в историю/диалог). `cancel` уважается: Esc/⏹ прерывает и локальную генерацию через `AiEvent::Cancelled` |
| `/nn` | `shell.rs::handle_command` | `/nn` — статус (архитектура, размер журнала/корпуса, параметры, словарь, энтропия) — **быстрое чтение кэша**, ничего не обучает; `/nn train` — принудительное переобучение с прогрессом по эпохам через `log_tx`/`bg_tasks`; в `/help` добавлено |

**Честность про масштаб.** Корпус на этой машине ~20 реплик (~4.6 КБ), то есть модель обучается
**наизусть**: она вспоминает стилистику и типовые формулировки журнала, а не сочиняет по-новому.
Зато фолбэк **работает без сети и без выгрузки VRAM**, а объём корпуса (и качество) растёт
автоматически по мере ведения диалогов — модель дообучается на своём же журнале. Все числа выше
называются честно в `/nn`.

**Почему окна BPTT, а не полный проход.** RNN по всей последовательности за один шаг стоил
O(N·H²) и в debug-сборке уходил за 300 с на тесте — то же сделало бы и живой фолбэк, и
`/nn train` неприемлемо медленными. Усечённое окно (`BPTT_WINDOW`) ограничивает стоимость шага
O(window·H²), а сквозной градиент через окна намеренно отсоединяется (truncated BPTT) —
стандартная практика для обучения RNN на длинных текстах. Скрытое состояние **переносится**
между окнами (не обнуляется), так что контекст сохраняется.

## AI backend — local Ollama, configured via env

`spawn_ai_request` (`ai_core.rs`) reads everything from the environment; there is no hardcoded
URL or key anywhere:

| Var | Default | Meaning |
|---|---|---|
| `VANGUARD_AI_URL` | `http://localhost:11434/v1/chat/completions` | OpenAI-compatible chat endpoint |
| `VANGUARD_AI_MODEL` | `qwen3.5:9b` | any Ollama tag; the default is a **hybrid** model, see below |
| `VANGUARD_AI_KEY` | `ollama` | sent as `Bearer`; Ollama ignores it |
| `VANGUARD_AI_KEEP_ALIVE` | `30m` | passed as `keep_alive`; `-1` = never unload. **Numeric values must be sent as a JSON number**: Ollama 0.40 rejects the *string* `"-1"` with 400 `time: missing unit in duration`, so `ai_core.rs` parses the env value as `i64` first and only falls back to a duration string (`30m`) when that fails |
| `VANGUARD_AI_REASONING_EFFORT` | *(empty)* | copied into the request body as `reasoning_effort`, but **only when non-empty**. **Empty/unset = field omitted, thinking runs full** (the current default — user chose «максимально умно» 2026-10-28); `none` = thinking off (~1 s, but no reasoning). `build_request` also always sends `num_predict: 2048`, which is what keeps full thinking from returning a truncated/blank answer — see the benchmark table below. |

The old `https://deepseek.com` + `sk-vanguard-key` placeholder is gone — that URL is the site's
front page, so its WAF answered 403 before any API logic ran. The startup log now prints
`>> CORE LNK: endpoint=… model=…` so a bad config is visible immediately.

### Speed is decided by VRAM, not by the Rust client

`nvidia-smi`: **RTX 3080 Ti = 12288 MiB**. A model heavier than that gets split onto the CPU and
generation collapses. Measured with `POST /api/chat` (it reports `load_duration` /
`prompt_eval_duration` / `eval_duration`), then cross-checked end-to-end on the same 3-prompt
run through `/v1/chat/completions`:

| | `qwen2.5-coder:32b` (21 GB) | `qwen2.5-coder:7b` (4.4 GB) |
|---|---|---|
| offload | `50%/50% CPU/GPU` | **100% GPU** (`size_vram == size`) |
| generation | **≈6 tok/s** | **≈136 tok/s** |
| same 3 prompts, wall time | 24 / 14.5 / 12.0 s | 0.96 / 0.56 / 0.45 s |
| protocol | 3/3 | 3/3 |

Prefill was never the problem (35 tokens in 86 ms ≈ 405 tok/s) and `load_duration` is ~10 ms
while the model stays resident — model size is the whole story: **keep any model ≤ ~11 GB** or
it silently slides onto the CPU. The Rust side contributes milliseconds (the request already
runs on a detached thread, so nothing blocks the UI, and tokio/async would change no measured
number). A bare `curl.exe` reports `total=0.30-0.54s` for a short reply where PowerShell's
`Invoke-WebRequest` reports 2.5 s for the identical call — never benchmark through it. It also
returns `Content` as **`byte[]`** only when the response lacks `charset=utf-8` (Cyrillic replies
come back as `string`), so decode by type or `ConvertFrom-Json` silently yields an array of .NET
fields instead of the timings.

`OLLAMA_FLASH_ATTENTION=1` is set in the **User** environment scope; it only reaches the daemon
on restart, so a freshly booted shell or a reinstalled Ollama may not have it.

`OLLAMA_CONTEXT_LENGTH=16384` is also set in the **User** scope (2026-11-09) and is the one that
decides whether full thinking returns an answer at all — see "The wall for full thinking is the
DAEMON's context window" below. It, too, only reaches a restarted daemon. Verify with
`curl http://localhost:11434/api/ps` (`context_length`), never by trusting the request body.

### Hybrid (thinking) models — `reasoning_effort`, not `think`

The default `qwen3.5:9b` (6.6 GB, 100% GPU, same as 7b) is a **hybrid** model: left to itself it
burns its whole budget on reasoning and answers in **18–44 s** instead of ~0.5–1.6 s. Measured on
`/v1/chat/completions` — the endpoint the app actually uses — for the trivial prompt `Say OK`
(`completion_tokens` / wall time):

| request field | completion_tokens | wall |
|---|---|---|
| *(omitted)* | 424 | 4.69 s |
| `"think": false` | 223 | 2.51 s |
| `"enable_thinking": false` | 225 | 2.52 s |
| `"reasoning_effort": "none"` | **2** | **0.33 s** |
| `"reasoning_effort": "medium"` | — | **HTTP 400** |

Two traps here:

- `think` / `enable_thinking` are the knobs that work on Ollama's **native** `POST /api/chat`
  (171 eval tokens for `Say OK` vs 2 with `"think": false`), but on the OpenAI-compatible
  `/v1/chat/completions` they are only *advisory* and still leave ~220 thinking tokens behind.
  Always benchmark on the endpoint the app uses.
- `reasoning_effort` values other than `"none"` are **rejected with HTTP 400**
  `"qwen2.5-coder:7b" does not support thinking` on models that cannot think. `"none"` is
  accepted by every model tested (7b, qwen3.5:9b, deepseek-r1:1.5b all return 200). The app
  sends the field only when `VANGUARD_AI_REASONING_EFFORT` is **non-empty**: the Settings window
  writes the var even when its box is blank, and the old `if let Ok(...)` guard then sent
  `"reasoning_effort": ""`, which Ollama treats inconsistently. Empty now means "omit the field"
  = full thinking, so the guard is `if let Ok(re) && !re.trim().is_empty()`.

**Current configuration: thinking is ON (full), with `num_ctx=16384` + `num_predict=8192`.** Since
2026-10-28 the user explicitly chose «максимально умно, ждать можно», so
`VANGUARD_AI_REASONING_EFFORT` is the **empty string** in the User scope (and in
`vanguard_settings.json`) — the field is then omitted and the model thinks on its full budget.

**The wall for full thinking is the DAEMON's context window, and `/v1` `num_ctx` does not set it**
(corrected 2026-11-09; the 2026-10-29 note below was a wrong attribution — see "The 2026-10-29
`num_ctx` conclusion was noise"). With Ollama's default window (4096) runaway reasoning fills it and
**squeezes `content` out entirely**: measured `comp=3653` at a ~443-token prompt (= 4096 − prompt)
with `finish=length, content=0`, i.e. a blank chat. The prompt itself was never the limit
(`qwen35.context_length` is 262144).

**Proof that `num_ctx` in the request body is ignored.** `/api/ps` reports the *actually loaded*
context, which is the ground truth:

| request | loaded ctx after (`api/ps`) |
|---|---|
| `POST /v1/chat/completions` with `"num_ctx": 16384` | **4096** (unchanged) |
| `POST /api/chat` with `"options": {"num_ctx": 16384}` | **16384** |

`num_ctx` is an Ollama-native option; the OpenAI-compatible endpoint takes only OpenAI fields and
silently drops it. So every `/v1` request kept reloading the model at 4096 while the body claimed
16384 — which is exactly why the answer went blank whenever reasoning got long.

**The fix is daemon-level**: `OLLAMA_CONTEXT_LENGTH=16384` in the **User** env scope (set 2026-11-09
on this machine), then restart `ollama serve`. Measured after the restart, same prompts, app-shaped
requests: **4/4 non-empty, all `finish=stop`** — including the CSV prompt that failed 100% before
(and `api/ps` now stays at 16384 across `/v1` calls).

**Plus a code-level guarantee, because the app cannot control the daemon config**: if a stream ends
with empty content *and* reasoning chunks had arrived, `spawn_ai_request` retries **once** with
`reasoning_effort: "none"` (`without_thinking()` rewrites the already-serialised body) and prints
`>> [CORE] thinking израсходовал окно контекста — повторяю без размышлений...`. Without the daemon
variable the user gets a real answer in 1–4 s instead of a blank chat. `SseOutcome::Done` carries
`reasoning_seen` precisely so this decision is a measurement, not a guess.

The same retry covers the **truncated** variant of the same failure, added 2026-11-09 after it was
measured live (`finish=length` with `content=159`, the `{"action_type":…` object never closed): the
condition there is `reasoning_seen && text.contains("\"action_type\"") && parse_action(text).is_none()`,
so a fragment of the protocol is re-asked instead of being shown as if it were an answer. The
condition is deliberately narrow — plain prose that ignores the protocol contains no `"action_type"`
and is **not** retried (each pointless retry would cost another 1–4 s); `plain_text_without_protocol_is_not_retried`
is the regression test for that boundary, `truncated_protocol_answer_is_retried_without_thinking`
for the retry itself. Both run against a fake SSE server (`fake_sse_backend`), so the real network
contour is exercised, and both are serialised by a `Mutex` because they swap the process-wide
`VANGUARD_AI_URL`.

### The 2026-10-29 `num_ctx` conclusion was noise

Measured 2026-10-29 on the real 1313-char prompt, 3 code prompts, `qwen3.5:9b`:

| config | avg wall | nonEmpty | valid protocol | with code |
|---|---|---|---|---|
| no `num_ctx` + `num_predict=2048` | 17.7 s | 2/3 | 2/3 | 2/3 |
| `num_ctx=16384` + `num_predict=8192` | 7.1 s | 3/3 | 3/3 | 3/3 |

That looked like causation and was written down as such. It was not: **both** configurations ran on
a 4096 window (see the table above), so the difference was sampling variance — the same prompt flips
between `content=0` and a good answer run to run. The honest reading of that table is only that
"full thinking on a small window is flaky". `build_request` still sends `num_ctx=16384`
(harmless, honored by non-Ollama servers) but the comment there now says outright that Ollama
ignores it.

**Why not just turn thinking off?** Measured 5-way on the same 3 code prompts (2026-10-29, all at the
default 4096 window):

| config | avg wall | nonEmpty | valid | with code |
|---|---|---|---|---|
| 9b **full** thinking, **no `num_ctx`** | 37.3 s | 1/3 | 1/3 | 1/3 |
| 9b full + `num_ctx=16384` in body (ignored) | 7.1 s | 3/3 | 3/3 | 3/3 |
| 9b `none` (thinking off) | 3.7 s | 3/3 | 2/3 | 2/3 |
| 9b `low` | 36.9 s | **0/3** | 0/3 | 0/3 |
| 9b `medium` | 26.7 s | 1/3 | 1/3 | 1/3 |
| `qwen2.5-coder:7b` (no effort) | 2.9 s | 3/3 | 3/3 | 3/3 |

- **`low`/`medium` are broken on this endpoint** (1–2 of 3 non-empty) — do not "split the difference"
  with them. Originally blamed on the missing `num_ctx`, but **re-measured 2026-11-09 with
  `num_ctx=16384` shipped**: `low` 27.1 s / **1/3 non-empty**, `medium` 30.7 s / 2/3, both failing
  as `finish=length, content=0` after ~37 s. They are *slower* than full thinking (18.2 s) and less
  reliable — a strictly worse setting on this endpoint, not a middle ground. Latest 4-way numbers
  with the shipped headroom: full 18.2 s (3/3 non-empty, 2/3 valid), `none` 3.3 s (3/3, 2/3),
  coder:7b 3.6 s (3/3, **3/3**), `low` 1/3, `medium` 2/3.
- **`qwen2.5-coder:7b` is the measured code-winner** (3/3 everything, fastest, 2.9 s) — but it is
  **not** a candidate for the default model. Benchmarked on chat/persona (3 Russian prompts through
  the real system prompt, 2026-10-29): it held the `TextResponse` protocol 3/3 yet produced
  **garbled roleplay** («братец за братом к Воронову — чайка без крыльев…» on «Кто ты?») and thin
  answers — it is a code specialist, not a persona model. `qwen3.5:9b` stayed coherent and on-character
  every time (and now codes reliably thanks to `num_ctx`). So: **9b = default (chat + code),
  coder:7b = opt-in only** for pure-code work via `VANGUARD_AI_MODEL` where the «Ви» persona matters
  less than throughput.
- `none` stays the reliable fallback (3/3 content, 2/3 protocol) if thinking is ever turned off.

Protocol holds in every row. `num_predict` alone (without `num_ctx`) does **not** make full thinking
safe — measured `comp=3646 > num_predict=2048` while `content=0`, i.e. the cap was not the binding
constraint; the context window was.

Thinking is safe for the app's SSE path: a streamed response carries `delta.reasoning`,
`delta.content` and `delta.role` as **separate** fields and reasoning never leaks into
`content` — checked on a real 361-chunk stream, whose assembled content was clean
`{ "response": "2 + 2 = 4" }`. The visible cost is that `extract_preview` finds no `"text"` for
the first ~350 chunks, so nothing of the *answer* shows while the model thinks — the chat now says
`>> [CORE] Модуль думает...` instead of sitting silent (see the `AiEvent::Thinking` bullet), and
`is_ai_streaming` holds the input line shut meanwhile.

Four vars are set in the **User** environment scope on this machine: `VANGUARD_AI_MODEL=qwen3.5:9b`,
`VANGUARD_AI_REASONING_EFFORT=` (**empty** = full thinking; set 2026-10-28, kept 2026-10-29),
`OLLAMA_FLASH_ATTENTION=1` and `OLLAMA_CONTEXT_LENGTH=16384` (set 2026-11-09 — without it the daemon
loads a 4096 window and full thinking returns empty answers). Ollama does **not** autostart
here, so the daemon must be launched manually (`ollama serve`) before `cargo run`, and
`curl http://localhost:11434/api/ps` shows what is resident.

`OLLAMA_FLASH_ATTENTION=1` only reaches the daemon **on restart**: a daemon started before the var
was set does not see it. The current daemon was launched from a shell that had the var, so it
should have inherited it — but this is *inference, not measurement*. No API endpoint reports
whether flash attention is active, and no before/after comparison was ever run, so **do not treat
any speed number here as attributable to it**. If you want to settle it, restart the daemon and
compare `eval_duration` for the same prompt against a build with the var removed.

### Conversation history — the request is no longer stateless

`spawn_ai_request` takes a `history: Vec<(String, String)>` argument and builds
`[system, ...history..., user]`. It used to send exactly `[system, user]`, so the model had no
memory of previous turns at all. The `VanguardAI::history` **string** that existed alongside
`messages` was written by `save_code_if_exists` and **read by nobody** — it has been deleted
during a readability cleanup; `messages` is now the single copy of the dialogue.

- The dialogue lives in `VanguardAI::messages` (`src/core/shell.rs`), capped at `MAX_HISTORY_MESSAGES`
  (24 = 12 exchanges). Ten exchanges measurably cost +0.4 s of prefill (309 → 1169 prompt
  tokens), which is why there is a cap instead of "keep everything".
- `app.rs::send_ai_query` calls `push_user` **before** spawning, and
  `check_ai_stream::ExecuteAction` calls `push_assistant` with the text `execute_ai_action`
  returned. Both ends are needed: without the assistant half the history would be a list of
  questions the model never answered.
  - **Exception — AI-requested Rust compilation.** That path is now async (`Request::CompileRust`
    over IPC), so `push_assistant` gets a placeholder acknowledgement ("Компиляция Rust ушла в
    ядро…") at dispatch time, not the real result. The compile result arrives later as
    `AiEvent::ActionOutput` and is **not** pushed into history — otherwise a slow `rustc` would
    land in the dialogue after a *newer* user message and scramble the turn order.
- On `AiEvent::Error` the trailing user message is popped, otherwise the next request would
  show the model a prompt it never got to answer.
- `/reset` and `Ctrl+L` go through `clear_memory`, which now clears `messages` too.

Runtime requirement: the Ollama daemon must be reachable, but the app no longer needs a human to
start it. `ai_core::ensure_local_backend` (added 2026-11-09) runs on the `Attempt::Net` branch —
i.e. only when the request could not even connect — and, **only for a loopback address**, calls
`core::ollama::spawn_serve()` (which searches `VANGUARD_OLLAMA_EXE`, then the usual
`Programs\Ollama` folder under `%LOCALAPPDATA%`, `ProgramFiles`, `ProgramFiles(x86)`, then PATH;
see the module map), polls the port for up to 15 s and retries the request once. Measured live 2026-11-09 with the daemon killed:
`было_запущено=false, теперь_отвечает=true` in 0.98 s (`cargo test --lib live_ollama_autostart --
--ignored`). Two details worth keeping: the spawn is throttled to one attempt per minute per
process (a broken install would otherwise fork a process per request), and a non-loopback
`VANGUARD_AI_URL` is never auto-started — a remote server is not ours to launch.
Consequence: the chat works straight after a reboot; the previous "Сетевой сбой шины ИИ (ureq
error)" only appears if the binary is missing and the local NN fallback also has nothing to say.
On this box the shim starts `ollama app.exe` (the tray), which then owns `ollama.exe serve` — that
tray window is expected, not a leak.

Protocol: `generate_system_prompt` must keep listing **all three** `action_type` values (the
`4. Системная команда` example plus the "no other values" sentence) — verified on the real
prompt, 7b and 32b then both return valid `VanguardAction` JSON 3/3. With the old 3-example
prompt 7b invented `action_type: "SystemCheck"` (32b happened to guess `SystemCommand`) and the
answer fell into the `TextResponse` fallback, dumping raw JSON into the chat. Do not trim those
lines for brevity. `deepseek-r1:1.5b` ignores the protocol entirely and survives only thanks to
that same fallback.

`keep_alive` **is** honoured on `/v1/chat/completions` — the endpoint the app actually uses —
not just on `/api/chat`: a `/v1` request refreshed `/api/ps`'s `expires_at` to +30 min (the
value sent in the body) instead of the 5 min default. `http_status_as_error(false)` is set on
the agent so 4xx/5xx reach the body-reading branch and the provider's real reason is shown
instead of a bare `http status: NNN`.

Measured 2026-10-12 (cold = model evicted after idle, the "first request hangs" complaint):
`/api/chat` trivial prompt, `qwen3.5:9b` — **cold 8.23 s total, of which `load_duration` 6.36 s**
(re-reading 5.6 GB into VRAM), vs **warm 1.14 s total, `load_duration` 0.011 s**. With
`keep_alive:-1` `/api/ps` shows `expires_at` year **2319** and `size_vram == size` — the model
never leaves the GPU, so idle time no longer costs anything on the next query. The only
remaining cold case is the very first request after `ollama serve` starts. Remember the string
trap above: the *string* `"-1"` fails with HTTP 400 before any of this runs.

ureq specifics (verified against the pinned crate source, `ureq` 3.4.2):

- `Cargo.toml` enables `features = ["native-tls"]` **only** — the `json` feature is off, so
  `send_json()` is unavailable (it is gated `#[cfg(feature = "json")]`). The code must serialize
  with `serde_json::to_string` and pass the `String` to `.send(...)`.
- ureq 3.4.2 has `header(key, value)`; there is **no `with_header()`** anywhere in the crate.
  A `with_header(...)` call fails with E0599, which then cascades into bogus
  `E0277: the size for values of type str cannot be known` errors on later `match` arms — one
  broken method call, several confusing errors. `&String` values are fine (`TryFrom<&String>`
  exists), so the fix is the rename alone.
