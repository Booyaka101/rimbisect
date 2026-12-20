"""Stands in for RimWorldWin64.exe in test_trial.py: writes a log and probe events the way
the game and the probe do, following the scenario named in FAKE_SCENARIO."""

import json
import os
import sys
import time

args = sys.argv[1:]
if "-logFile" in args:
    log = open(args[args.index("-logFile") + 1], "a", encoding="utf-8")
else:
    # Waylith (1.7): the log is a fixed file the game truncates at every start.
    log = open(os.environ["FAKE_PLAYER_LOG"], "w", encoding="utf-8")
events = open(os.environ["RIMBISECT_EVENTS"], "a", encoding="utf-8")
with open(os.environ["FAKE_PID_FILE"], "w") as fh:
    fh.write(str(os.getpid()))

waylith = "-logFile" not in args


def say(line):
    if waylith:
        level = "ERROR" if line.startswith(("XML error", "Crash")) else " INFO"
        line = f"2026-10-13 12:00:00.000 {level} [Verse] {line}"
    log.write(line + "\n")
    log.flush()


def emit(kind, text=None, suspect_package_ids=None):
    event = {"event": kind} if text is None else {"event": kind, "text": text}
    if suspect_package_ids:
        event["suspect_package_ids"] = suspect_package_ids
    events.write(json.dumps(event) + "\n")
    events.flush()


scenario = os.environ["FAKE_SCENARIO"]
say("Mono path[0] = 'fake'")
running = os.environ.get("FAKE_RUNNING")
if scenario == "late_start":
    say("Patching exception in a mod constructor: rimbisectNoSuchField")
    time.sleep(1)
emit("started", "\n".join(running.split(",")) if running else None)
if scenario == "settings":
    savedata = next(a for a in args if a.startswith("-savedatafolder=")).split("=", 1)[1]
    with open(os.path.join(savedata, "Config", "Mod_Example_Settings.xml"), "w") as fh:
        fh.write("changed by a mod")
if scenario == "save":
    savedata = next(a for a in args if a.startswith("-savedatafolder=")).split("=", 1)[1]
    with open(os.path.join(savedata, "Config", "Prefs.xml"), encoding="utf-8") as fh:
        prefs = fh.read()
    with open(os.path.join(savedata, "Saves", "autostart.rws"), encoding="utf-8") as fh:
        save = fh.read()
    # The real game only loads autostart in dev mode, and -quicktest would start a new colony.
    dev_mode = "<devMode>True</devMode>" in prefs and not os.path.exists(
        os.path.join(savedata, "Config", "DevModeDisabled"))
    if dev_mode and "-quicktest" not in args:
        emit("error", f"loaded {save}, pauseOnLoad {'<pauseOnLoad>False' in prefs}, "
                      f"told {os.environ.get('RIMBISECT_SAVE')}")
    emit("map_ready")
    emit("done", "1200")
    say("RIMBISECT_DONE")
    sys.exit(0)
if scenario == "late_line":
    emit("map_ready")
    emit("done")
    time.sleep(0.5)
    say("XML error: <rimbisectNoSuchField>1</rimbisectNoSuchField> doesn't correspond to any field")
    say("RIMBISECT_DONE")
    say("XML error: after the probe finished, so it does not count: rimbisectNoSuchField")
    sys.exit(0)
if scenario in ("pass", "log_reset", "settings", "paused"):
    emit("error", "Some unrelated error")
    if scenario == "log_reset":
        emit("log_reset")
    emit("map_ready")
    say("RIMBISECT_MAP_READY")
    if scenario == "paused":
        say("RIMBISECT_CLOSED HugsLib.News.Dialog_UpdateFeatures")
        emit("closed", "HugsLib.News.Dialog_UpdateFeatures")
    emit("done", "1200")
    say("RIMBISECT_DONE")
    sys.exit(0)
if scenario == "error":
    emit("error", "Could not resolve cross-reference to Verse.ThingDef named Widget_12 (wanter=thingDef)")
elif scenario == "harmony_blame":
    emit("error", "Unrelated startup warning", ["author.unrelated"])
    emit("error", "Could not resolve cross-reference to Verse.ThingDef named Widget_12 (wanter=thingDef)",
         ["Author.Culprit", "author.secondary"])
elif scenario == "logline":
    say("XML error: <rimbisectNoSuchField>1</rimbisectNoSuchField> doesn't correspond to any field")
elif scenario == "exit":
    say("Crash!!!")
    for line in ("", "=" * 65, "	Managed Stacktrace:", "=" * 65, "=" * 65):
        say(line)
    sys.exit(1)
elif scenario == "exit_unterminated":
    log.write("XML error: rimbisectNoSuchField, and no newline before the crash")
    log.flush()
    sys.exit(1)
elif scenario == "fallback":
    say("Caught exception while loading play data but there are active mods other than Core. "
        "Resetting mods config and trying again.")
    say("The exception was: System.InvalidOperationException: boom")
elif scenario == "gave_up":
    emit("error", "Exception from asynchronous event: System.InvalidOperationException: boom\n  at Some.Frame ()")
    emit("gave_up", "Error generating map: An error occurred while generating the map.")
elif scenario == "slow_map":
    time.sleep(1.5)
    emit("map_ready")
time.sleep(60)
