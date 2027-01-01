# Changelog

## 1.1.0 - 2027-01-01

RimWorld 1.7 Waylith and constructor stack-frame fixes, `--suspects`, and CLI/reporting
tightening.

- Fixed `Probe.cs` `FramePattern` so `Type..ctor(...)` and `Type..cctor(...)` stack frames
  capture the declaring type and `.ctor`/`.cctor` method accurately instead of swallowing
  the first dot, extended `FramePattern` and `ResolveType` for compiler-generated
  closure/iterator nested types (`Type+<>c`), and rebuilt `probe/Assemblies/RimbisectProbe.dll`
  against RimWorld 1.6 Managed assemblies.
- Added `UnityStubs.`, `Microsoft.`, `Brutal.`, `Waylith.`, and `Verse.Log.` to
  `src/signature.rs` `FRAMEWORK` so unrelated 1.7 errors do not collapse onto logging or
  engine wrapper frames, and fixed `clean_method` so `Type..ctor` and `Type..cctor` keep
  the class name.
- Added `--suspects ID[,ID]` and `--dry-run` on `rimbisect bisect` (`--suspects` tests
  nominated packageIds ahead of Harmony blame and `--priors`, falling back to full binary
  halving if innocent, and persists across `resume`; `--dry-run` validates inputs and
  prints the plan without launching RimWorld).
- Added `rimbisect errors [LOG_FILE]` (offline Unity 1.6 / Waylith 1.7 `Player.log` error
  grouper with `--match-text` hints), `rimbisect runs`, and `rimbisect clean --keep N`.
- Added outdated `supportedVersions` and violated `<loadAfter>`/`<loadBefore>` diagnostics
  to `rimbisect mods`.
- Capped copied Waylith `Player.log` snapshots at 64 MiB (head + tail halves with a
  truncation marker) so frame-loop floods cannot exhaust disk space.
- Added Linux and macOS Steam, config, executable, workdir (`XDG_DATA_HOME` /
  `Application Support`), and `pgrep` process discovery targeting standard installs
  (live RimWorld runs remain verified on Windows only).
- Validated CLI flags (`--keep`, `--suspects`, `--match`/`--match-text`/`--slower-than`,
  `--pick`, `--since`, `--priors`, `--save`) before `preflight` and game-lock acquisition.
- Included `errorsLogged` in `NOT_REPRODUCED` reports so missed `--match`/`--match-text`
  runs show what the game logged.
- Tightened `resume --timeout` validation to reject values below the saved timeout and
  require a higher `--timeout` or `--repeats` when retrying an unresolved inconclusive run
  (including empty `trials.jsonl` inconclusive runs).
- Reported conflicting `About.xml` `<loadBefore>`/`<loadAfter>` declarations (including
  `_steam` base-ID matching) alongside `--check-order` fixes and added a summary note
  when a load-order fix is found.
- Handled `\\` and `\"` escapes in one pass in `parse_vdf`.
- Consolidated repeated `report::build` call sites in `src/cli.rs` via `ReportContext`.
- Updated `PROGRESS.md`, `README.md`, and `.github/readme-spec.json` (dropped frozen
  `pypi` telemetry tracking for `0.4.1`).

## 1.0.0 - 2026-12-29

Ported the `rimbisect` CLI from Python and PyInstaller to a single standalone Rust binary
(edition 2021, MSRV 1.85), while keeping the in-game C# probe (`probe-src/Probe.cs` and
embedded `RimbisectProbe.dll`) intact.

- Full CLI, search, Harmony blame, `--priors`, `--check-order`, `--save`, `resume`, `check`,
  `mods`, guided mode, and RimWorld 1.6 / 1.7 Waylith parity verified against the Python
  `0.4.1` baseline.
- Embeds `probe/About/About.xml` and `probe/Assemblies/RimbisectProbe.dll` directly inside
  the release binary via `include_bytes!`, eliminating Python and PyInstaller packaging.
- Cross-platform GitHub Actions CI and Release workflows build `rimbisect.exe`,
  `rimbisect-linux-x86_64`, `rimbisect-macos-aarch64`, and `SHA256SUMS.txt`.
- PyPI stays frozen at `0.4.1` (the last Python release); future releases ship on GitHub
  Releases.

## 0.4.1 - 2026-12-26

- Normalize author and copyright metadata to `Christo Bosch <cbosch101@gmail.com>` in
  `pyproject.toml` and `LICENSE` (#10).

## 0.4.0 - 2026-12-20

Harmony stack-frame blame, prior-guided bisection, and topological load-order delta-debugging.

- The probe (`probe-src/Probe.cs`, rebuilt `RimbisectProbe.dll`) inspects exception stack
  frames and calls `Harmony.GetPatchInfo` via guarded reflection when Harmony is loaded
  (safe no-op when Harmony is absent), emitting ranked `suspect_package_ids` on probe JSON
  error events.
- `rimbisect bisect` accepts `--priors <json>` exported by `rimpatch --export-priors`
  (`schema_version: 1`) and combines live Harmony blame, error-referenced def owners and
  patchers, and static priors to test top suspect subsets ahead of binary halving while
  preserving every confirmation check.
- `rimbisect bisect --check-order` runs a topological swap delta-debugger on failing
  subsets of 2 to 4 mods (respecting hard dependencies) and emits minimal `<loadAfter>`
  XML rules in `report.json` and `report.txt` when reordering avoids the error.

## 0.3.0 - 2026-10-13

Runs on RimWorld 1.7 (the `unstable` Steam beta, on the new Waylith engine) with all
1.6 behavior unchanged. Verified live on 1.7.4976 rev1043; the observed engine
differences are recorded in PROGRESS.md.

- 1.7's executable is `RimWorld.exe`. Finding the install accepts either it or
  `RimWorldWin64.exe`, and "RimWorld is already running" now checks both names, since
  on 1.7 only one game can hold the log at a time.
- 1.7 ignores `-logFile` and always writes `Logs\Player.log` under the player's config
  folder, rewriting it at every start. Trials tail that file where it is, notice when
  the game starts it over, and still leave each trial's own log copy in the run folder.
- Every 1.7 log line carries a "time level [category]" prefix. `RIMBISECT_DONE`, probe
  lines, the load-fallback lines and `--match`/`--match-text` are read through it, so
  both versions' logs work the same way.
- The version string ("1.7.4976 rev1043") and `<v1.7>` blocks in `About.xml` are read
  as 1.6's were; `mods` and the reports print 1.7 correctly.
- The probe mod lists 1.7 in its supportedVersions and runs unchanged on 1.7 through
  the engine's Unity compatibility redirects; no rebuild was needed.
- If a later 1.7 build moves `Logs\Player.log` again, a trial stops with "the game
  wrote nothing to ... a game update may have moved its log" after half a minute
  instead of waiting out `--timeout`, so an unstable-branch surprise is visible
  immediately.

## 0.2.2 - 2026-09-30

A second review pass. Runs started by 0.2.1 can't be resumed with 0.2.2.

Search:

- When the error showed up once and then not again, a search that went on after the
  first cause, or after the list without the changed mods, trusted that one failure and
  could run for hundreds of trials naming innocent mods. Each search now checks the list
  it starts from again and stops as inconclusive when it passes.
- Cutting a group of culprits down no longer trusts a pass it saw earlier; it runs that
  list again.
- `resume` refuses to lower `--repeats`, and refuses to try an inconclusive run again with
  options that would stop it the same way.

Trials:

- A mod that throws an error every frame kept the probe from ending the trial, which then
  waited out the whole `--timeout`. The probe now gives up after half a minute without an
  update and the trial counts as a crash.
- Files a mod writes into the save data folder, like its own settings folder, no longer
  carry over into the next trial.
- Closing the console window mid-trial no longer records that trial as a crash.

Mods:

- `About.xml` is read the way the game reads it: text that isn't valid UTF-8, tags in the
  wrong case, a file the game can't parse, a missing packageId and a mod folder without
  `About.xml` all give the mod the id the game uses, where rimbisect used to drop it and
  warn that it wasn't installed.
- A `_steam` entry left in the mod list after its local copy was removed counts as the
  Workshop copy, as in the game.
- Two Workshop copies of the same mod are reported as installed twice.

Guided mode and progress:

- Double-clicking the exe after an inconclusive run offers to try it again from where it
  stopped, with more repeats or a longer timeout depending on why it stopped.
- The culprits are named once more at the end, since the trial list pushes them out of
  view.
- The window title shows the trial count, and the terminal bell rings when a run longer
  than five minutes ends.

## 0.2.1 - 2026-09-30

A review pass over 0.2.0. Runs started by 0.2.0 can't be resumed with 0.2.1.

Search:

- An error that shows up only some of the time could send the search down the wrong
  half and blame mods that never fail. The full list runs again once the search
  narrows, and a pass there stops the run as inconclusive instead of 190 trials later.
- A group of mods is cut down to the ones it needs, so a mod kept in by a lucky pass
  isn't named.
- When every trial either failed or crashed, the check that the game fails without any
  mods was skipped and the search named a string of innocent mods. Crashes no longer
  count as a pass for that.

Save mode:

- A save no longer fails to load when dev mode was turned off for good in the game's
  options.
- When the game stays at the main menu instead of loading the save, the trial ends after
  about ten seconds as a crash instead of waiting out the timeout.
- Game time is counted for the whole game, not the current map, so a save that opens on
  the world view or has several maps settles too. Settle is at least five real seconds.

Errors:

- Signatures take the first stack frame outside .NET and Unity, so unrelated errors
  failing in the same dictionary lookup stay apart.
- RimWorld's "Duplicate stacktrace" lines join the error they repeat.
- The errors list in the report is numbered like the one `--pick` uses.

Runs:

- `resume` takes `--repeats`, `--timeout`, `--pick` and `--json`, and resuming an
  inconclusive run with `--repeats` or `--timeout` tries again from where it stopped.
- `resume` refuses a run started by another rimbisect version, and a save run whose save
  copy is gone.
- Closing the console window stops the game and removes the probe from `Mods`.
- A second rimbisect on the same game is refused.
- A run that was killed mid-write no longer leaves a broken `run.json` or trial line.
- The save copy is deleted when a run finishes, except an inconclusive one.
- Guided mode asks for the RimWorld folder when it can't find it, strips the quotes from
  a dragged path, shows how far an unfinished run got, and starts a new run when the old
  one can't go on.

## 0.2.0 - 2026-09-30

- `rimbisect.exe`, a single file on the release page that needs no Python. Double-click
  it and it asks what it needs; from a terminal it takes the same commands as before.
- `rimbisect resume` goes on with a run that was stopped or crashed. Trials that already
  gave an answer are not run again. A double-click offers to resume an unfinished run.
- `--save NAME` loads a copy of one of your saves instead of starting a new colony, for
  errors that only show up in your game.
- When picking the error, exceptions are listed first, and typing a piece of an error's
  text finds it among all of them.
- The probe runs the settle time at the game's fastest speed, so passing trials are
  shorter.
- A native crash's excerpt in the report no longer shows Mono's empty banner lines.

## 0.1.0 - 2026-09-30

First release.

- `rimbisect bisect` finds the mod, or the set of mods that only fail together, behind
  an error you pick from the log, a piece of text, a regex, a slow start or a crash.
- Trials keep dependencies loaded and your load order intact, and run on a throwaway
  copy of your Config folder, so your mod list, settings and saves are never written.
- A confirm run without the culprit finds separate causes of the same error.
- `rimbisect check` saves a known good list; the next bisect tries recently changed
  mods first.
- `rimbisect mods` shows the mod list with missing dependencies and incompatibilities.

See the README for how it works and what it can't do.
