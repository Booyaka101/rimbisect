using System;
using System.Collections;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Reflection;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;
using UnityEngine;
using UnityEngine.SceneManagement;
using Verse;

namespace RimbisectProbe
{
    // Inert unless rimbisect launched the game: it sets RIMBISECT_EVENTS to the file the
    // trial watches, and everything is written there as JSON lines.
    public static class Probe
    {
        public static readonly string EventsPath = Environment.GetEnvironmentVariable("RIMBISECT_EVENTS");
        public static bool Active => !string.IsNullOrEmpty(EventsPath);

        public static readonly float Settle = ReadSettle();
        private static readonly bool SaveMode = Environment.GetEnvironmentVariable("RIMBISECT_SAVE") == "1";

        private static float ReadSettle()
        {
            float value;
            string raw = Environment.GetEnvironmentVariable("RIMBISECT_SETTLE");
            return float.TryParse(raw, NumberStyles.Float, CultureInfo.InvariantCulture, out value) ? value : 20f;
        }

        private static readonly object Gate = new object();
        private static bool started;
        private static bool sawPlayScene;
        private static bool gaveUp;
        private static Timer watchdog;
        internal static bool staticsDone;
        private static int idleWatches;
        private static int stalledWatches;
        private static long lastUpdate;

        private static StreamWriter events;
        private static int messagesSeen;

        private static readonly FieldInfo LogCapped =
            typeof(Log).GetField("reachedMaxMessagesLimit", BindingFlags.NonPublic | BindingFlags.Static);
        private static readonly FieldInfo LogCount =
            typeof(Log).GetField("messageCount", BindingFlags.NonPublic | BindingFlags.Static);

        // Matches Unity ("Namespace.Type:Method (args)" or "Namespace.Type.Method (args)")
        // and .NET ("  at Namespace.Type.Method (...)") stack frames, including Harmony dynamic wrappers.
        private static readonly Regex FramePattern = new Regex(
            @"(?:^|\bat\s+)(?:\(wrapper[^\)]*\)\s+)?([A-Za-z_](?:[A-Za-z0-9_.`+<>]*[A-Za-z0-9_`+<>])?)(?:[:.])(\.c?ctor|[A-Za-z_<][A-Za-z0-9_<>`|]*)\s*\(",
            RegexOptions.Compiled);
        private static readonly Regex DynamicPatchSuffix = new Regex(@"_Patch\d+$", RegexOptions.Compiled);
        private static readonly string[] PatchBucketNames = { "Prefixes", "Postfixes", "Transpilers", "Finalizers" };
        private static MethodInfo harmonyGetPatchInfo;
        private static bool harmonyLookupDone;

        // Titles of the dialogs the game shows when it abandons map generation or loading.
        private static readonly string[] GiveUpTitleKeys =
        {
            "ErrorWhileGeneratingMapTitle", "ErrorWhileLoadingMapTitle",
            "ErrorWhileLoadingAssetsTitle", "RecoveredFromErrorsDialogTitle",
        };

        public static void Start()
        {
            if (!Active || started)
            {
                return;
            }
            started = true;
            Application.logMessageReceivedThreaded += OnLog;
            SceneManager.sceneLoaded += OnSceneLoaded;
            watchdog = new Timer(_ => Watch(), null, 500, 500);
            // Errors logged before this mod's constructor ran (assembly loading, earlier mod
            // constructors) are only in Verse's own queue, which has no lock to take.
            try
            {
                foreach (LogMessage message in Log.Messages.ToList())
                {
                    if (message.type == LogMessageType.Error)
                    {
                        Emit("error", message.text, message.repeats, BlameStackTrace(message.text));
                    }
                }
            }
            catch (Exception)
            {
                Emit("error", "rimbisect probe: could not read the errors logged before it loaded", 1);
            }
            Emit("started", string.Join("\n", LoadedModManager.RunningModsListForReading.Select(m => m.PackageId)), 1);
            HoldOffLogCap();
            KeepLogging();
        }

        private static void Watch()
        {
            KeepLogging();
            CheckErrorDialogs();
            CheckStillAtMenu();
            CheckStillUpdating();
        }

        internal static void Updated()
        {
            Interlocked.Exchange(ref lastUpdate, DateTime.UtcNow.Ticks);
        }

        // Root_Play wraps a whole frame in one try/catch, so a mod that throws every frame
        // before the game components update also keeps the probe from ending the trial.
        private static void CheckStillUpdating()
        {
            if (!sawPlayScene)
            {
                return;
            }
            bool loading;
            try
            {
                loading = LongEventHandler.AnyEventNowOrWaiting;
            }
            catch (Exception)
            {
                loading = true;
            }
            bool updated = DateTime.UtcNow.Ticks - Interlocked.Read(ref lastUpdate) < TimeSpan.TicksPerSecond;
            stalledWatches = loading || updated ? 0 : stalledWatches + 1;
            if (stalledWatches >= 60)
            {
                GiveUp("the game stopped updating, as it does when an error is thrown every frame");
            }
        }

        // The game only loads the save when it starts in dev mode; otherwise, or when a mod
        // gets in the way, it sits at the main menu until the trial times out.
        private static void CheckStillAtMenu()
        {
            if (!SaveMode || !staticsDone || sawPlayScene)
            {
                return;
            }
            try
            {
                idleWatches = LongEventHandler.AnyEventNowOrWaiting ? 0 : idleWatches + 1;
            }
            catch (Exception)
            {
                idleWatches = 0;
            }
            if (idleWatches >= 20)
            {
                GiveUp("the game stayed at the main menu instead of loading the save");
            }
        }

        // After 10,000 messages RimWorld stops logging until someone clears the debug log, so
        // an error that comes after a flood of unrelated ones would never be seen. Its counter
        // is set back every 5,000 messages so it never gets there; KeepLogging switches
        // logging back on if it did anyway.
        private static void HoldOffLogCap()
        {
            try
            {
                LogCount?.SetValue(null, 0);
            }
            catch (Exception)
            {
                // KeepLogging still catches the cap, half a second late.
            }
        }

        private static void KeepLogging()
        {
            try
            {
                if (LogCapped != null && (bool)LogCapped.GetValue(null))
                {
                    Log.ResetMessageCount();
                    Emit("log_reset", null, 1);
                }
            }
            catch (Exception)
            {
                // Logging stays off; the trial still ends on done or the timeout.
            }
        }

        // When map generation throws, or loading fails and the game falls back to Core alone,
        // the game opens an error dialog and waits for a click that never comes; -quicktest
        // does not try again. Polled from a timer thread because loading can fail before any
        // main-thread hook of this mod exists.
        private static void CheckErrorDialogs()
        {
            try
            {
                WindowStack windows = Current.Root?.uiRoot?.windows;
                if (gaveUp || windows == null)
                {
                    return;
                }
                foreach (Window window in windows.Windows)
                {
                    if (window is Dialog_MessageBox box && GiveUpTitleKeys.Any(key => box.title == key.Translate().RawText))
                    {
                        GiveUp(box.title + ": " + box.text.RawText);
                        return;
                    }
                }
            }
            catch (Exception)
            {
                // The main thread changed the window list mid-read; the next tick looks again.
            }
        }

        private static void OnSceneLoaded(Scene scene, LoadSceneMode mode)
        {
            if (scene.name == "Play")
            {
                sawPlayScene = true;
            }
            else if (scene.name == "Entry" && sawPlayScene)
            {
                GiveUp("the game went back to the main menu");
            }
        }

        private static void GiveUp(string text)
        {
            lock (Gate)
            {
                if (gaveUp)
                {
                    return;
                }
                gaveUp = true;
            }
            watchdog?.Dispose();
            Emit("gave_up", text, 1);
        }

        private static void OnLog(string condition, string stackTrace, LogType type)
        {
            if (Interlocked.Increment(ref messagesSeen) % 5000 == 0)
            {
                HoldOffLogCap();
            }
            if (type == LogType.Exception)
            {
                string combined = string.IsNullOrEmpty(stackTrace) ? condition : condition + "\n" + stackTrace;
                Emit("error", combined, 1, BlameStackTrace(combined));
            }
            else if (type == LogType.Error || type == LogType.Assert)
            {
                IList<string> suspects = string.IsNullOrEmpty(stackTrace) ? null : BlameStackTrace(stackTrace);
                Emit("error", condition, 1, suspects);
            }
        }

        private static MethodInfo FindHarmonyGetPatchInfo()
        {
            if (harmonyGetPatchInfo != null || harmonyLookupDone)
            {
                return harmonyGetPatchInfo;
            }
            try
            {
                foreach (Assembly asm in AppDomain.CurrentDomain.GetAssemblies())
                {
                    Type harmonyType = asm.GetType("HarmonyLib.Harmony", false)
                        ?? asm.GetType("Harmony.HarmonyInstance", false);
                    if (harmonyType == null)
                    {
                        continue;
                    }
                    MethodInfo method = harmonyType.GetMethod(
                        "GetPatchInfo",
                        BindingFlags.Public | BindingFlags.Static,
                        null,
                        new[] { typeof(MethodBase) },
                        null);
                    if (method != null)
                    {
                        harmonyGetPatchInfo = method;
                        harmonyLookupDone = true;
                        return method;
                    }
                }
                if (staticsDone)
                {
                    harmonyLookupDone = true;
                }
            }
            catch (Exception)
            {
                // Harmony is optional; never let reflection failure break error logging.
            }
            return harmonyGetPatchInfo;
        }

        private static void BuildModMaps(
            out Dictionary<Assembly, string> assemblyToMod,
            out HashSet<string> activeNonOfficial)
        {
            assemblyToMod = new Dictionary<Assembly, string>();
            activeNonOfficial = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
            try
            {
                IReadOnlyList<ModContentPack> running = LoadedModManager.RunningModsListForReading;
                if (running == null)
                {
                    return;
                }
                foreach (ModContentPack mod in running)
                {
                    if (mod == null || mod.IsOfficialMod)
                    {
                        continue;
                    }
                    string pid = (mod.PackageId ?? string.Empty).Trim().ToLowerInvariant();
                    if (string.IsNullOrEmpty(pid) || pid == "rimbisect.probe")
                    {
                        continue;
                    }
                    activeNonOfficial.Add(pid);
                    if (mod.assemblies?.loadedAssemblies == null)
                    {
                        continue;
                    }
                    foreach (Assembly asm in mod.assemblies.loadedAssemblies)
                    {
                        if (asm != null && !assemblyToMod.ContainsKey(asm))
                        {
                            assemblyToMod[asm] = pid;
                        }
                    }
                }
            }
            catch (Exception)
            {
                // Mod list may not be populated during earliest startup exceptions.
            }
        }

        private const string MonoModPrefix = "MonoMod.Utils.DynamicMethodDefinition.";

        private static Type ResolveType(string rawTypeName, Assembly[] assemblies)
        {
            if (string.IsNullOrEmpty(rawTypeName))
            {
                return null;
            }
            string candidate = rawTypeName.StartsWith(MonoModPrefix, StringComparison.Ordinal)
                ? rawTypeName.Substring(MonoModPrefix.Length)
                : rawTypeName;
            foreach (Assembly asm in assemblies)
            {
                Type direct = asm.GetType(candidate, false);
                if (direct != null)
                {
                    return direct;
                }
            }
            // Legacy Harmony dynamic wrappers repeat the declaring type:
            // "Verse.Thing.Verse.Thing.Tick_Patch2" -> candidate is "Verse.Thing.Verse.Thing".
            int half = candidate.Length / 2;
            if (candidate.Length >= 3 && candidate.Length % 2 == 1 && candidate[half] == '.')
            {
                string left = candidate.Substring(0, half);
                if (string.Equals(left, candidate.Substring(half + 1), StringComparison.Ordinal))
                {
                    foreach (Assembly asm in assemblies)
                    {
                        Type unwrapped = asm.GetType(left, false);
                        if (unwrapped != null)
                        {
                            return unwrapped;
                        }
                    }
                }
            }
            // Compiler-generated closure/iterator/async nested types ("Ns.Patches+<>c") map back
            // to their declaring type when the nested type itself cannot be looked up directly.
            int nested = candidate.IndexOf('+');
            if (nested > 0)
            {
                string outer = candidate.Substring(0, nested);
                foreach (Assembly asm in assemblies)
                {
                    Type outerType = asm.GetType(outer, false);
                    if (outerType != null)
                    {
                        return outerType;
                    }
                }
            }
            return null;
        }

        private static void RecordSuspect(
            Dictionary<string, int> scores,
            Dictionary<string, int> firstSeen,
            string packageId,
            int weight,
            int frameIndex)
        {
            if (string.IsNullOrEmpty(packageId))
            {
                return;
            }
            string key = packageId.Trim().ToLowerInvariant();
            if (string.IsNullOrEmpty(key) || key == "rimbisect.probe" || key.StartsWith("ludeon.rimworld", StringComparison.Ordinal))
            {
                return;
            }
            int current;
            scores.TryGetValue(key, out current);
            scores[key] = current + weight;
            if (!firstSeen.ContainsKey(key))
            {
                firstSeen[key] = frameIndex;
            }
        }

        private static string ResolvePatchPackageId(
            object patch,
            Dictionary<Assembly, string> assemblyToMod,
            HashSet<string> activeNonOfficial)
        {
            if (patch == null)
            {
                return null;
            }
            Type patchType = patch.GetType();
            MethodInfo patchMethod = patchType.GetProperty("PatchMethod")?.GetValue(patch, null) as MethodInfo
                ?? patchType.GetField("patch")?.GetValue(patch) as MethodInfo;
            if (patchMethod?.DeclaringType != null)
            {
                string byAssembly;
                if (assemblyToMod.TryGetValue(patchMethod.DeclaringType.Assembly, out byAssembly))
                {
                    return byAssembly;
                }
            }
            string owner = patchType.GetProperty("owner")?.GetValue(patch, null) as string
                ?? patchType.GetField("owner")?.GetValue(patch) as string;
            if (!string.IsNullOrEmpty(owner))
            {
                string lowered = owner.Trim().ToLowerInvariant();
                if (activeNonOfficial.Contains(lowered))
                {
                    return lowered;
                }
            }
            return null;
        }

        private static void BlameHarmonyMethod(
            MethodInfo getPatchInfo,
            MethodBase method,
            int frameWeight,
            int frameIndex,
            Dictionary<Assembly, string> assemblyToMod,
            HashSet<string> activeNonOfficial,
            Dictionary<string, int> scores,
            Dictionary<string, int> firstSeen)
        {
            object patchInfo;
            try
            {
                patchInfo = getPatchInfo.Invoke(null, new object[] { method });
            }
            catch (Exception)
            {
                return;
            }
            if (patchInfo == null)
            {
                return;
            }
            Type infoType = patchInfo.GetType();
            var creditedThisMethod = new HashSet<string>(StringComparer.Ordinal);
            foreach (string bucketName in PatchBucketNames)
            {
                IEnumerable bucket = infoType.GetProperty(bucketName)?.GetValue(patchInfo, null) as IEnumerable
                    ?? infoType.GetField(bucketName)?.GetValue(patchInfo) as IEnumerable;
                if (bucket == null)
                {
                    continue;
                }
                int multiplier = bucketName == "Transpilers" || bucketName == "Prefixes" ? 3 : 2;
                foreach (object patch in bucket)
                {
                    string pid = ResolvePatchPackageId(patch, assemblyToMod, activeNonOfficial);
                    if (pid != null)
                    {
                        RecordSuspect(scores, firstSeen, pid, frameWeight * multiplier, frameIndex);
                        creditedThisMethod.Add(pid);
                    }
                }
            }
            IEnumerable owners = infoType.GetProperty("Owners")?.GetValue(patchInfo, null) as IEnumerable;
            if (owners != null)
            {
                foreach (object item in owners)
                {
                    string owner = item as string;
                    if (string.IsNullOrEmpty(owner))
                    {
                        continue;
                    }
                    string lowered = owner.Trim().ToLowerInvariant();
                    if (activeNonOfficial.Contains(lowered) && !creditedThisMethod.Contains(lowered))
                    {
                        RecordSuspect(scores, firstSeen, lowered, frameWeight * 2, frameIndex);
                    }
                }
            }
        }

        private static IList<string> BlameStackTrace(string text)
        {
            if (string.IsNullOrEmpty(text))
            {
                return null;
            }
            try
            {
                Dictionary<Assembly, string> assemblyToMod;
                HashSet<string> activeNonOfficial;
                BuildModMaps(out assemblyToMod, out activeNonOfficial);
                if (assemblyToMod.Count == 0 && activeNonOfficial.Count == 0)
                {
                    return null;
                }
                MethodInfo getPatchInfo = FindHarmonyGetPatchInfo();
                Assembly[] assemblies = AppDomain.CurrentDomain.GetAssemblies();
                var scores = new Dictionary<string, int>(StringComparer.Ordinal);
                var firstSeen = new Dictionary<string, int>(StringComparer.Ordinal);
                var seenMethods = new HashSet<MethodBase>();
                const BindingFlags flags = BindingFlags.Public | BindingFlags.NonPublic
                    | BindingFlags.Instance | BindingFlags.Static | BindingFlags.DeclaredOnly;

                string[] lines = text.Split('\n');
                int frameIndex = 0;
                foreach (string rawLine in lines)
                {
                    if (frameIndex >= 64)
                    {
                        break;
                    }
                    Match match = FramePattern.Match(rawLine.Trim());
                    if (!match.Success)
                    {
                        continue;
                    }
                    string rawTypeName = match.Groups[1].Value;
                    string cleanMethod = DynamicPatchSuffix.Replace(match.Groups[2].Value, string.Empty);
                    int frameWeight = Math.Max(1, 20 - frameIndex);
                    Type type = ResolveType(rawTypeName, assemblies);
                    if (type != null)
                    {
                        string directMod;
                        if (assemblyToMod.TryGetValue(type.Assembly, out directMod))
                        {
                            RecordSuspect(scores, firstSeen, directMod, frameWeight * 3, frameIndex);
                        }
                        if (getPatchInfo != null && !string.IsNullOrEmpty(cleanMethod))
                        {
                            IEnumerable<MethodBase> candidates = cleanMethod == ".ctor" || cleanMethod == ".cctor"
                                ? type.GetConstructors(flags).Cast<MethodBase>().Where(c => c.Name == cleanMethod)
                                : type.GetMethods(flags).Cast<MethodBase>().Where(m => m.Name == cleanMethod);
                            foreach (MethodBase candidate in candidates)
                            {
                                if (seenMethods.Add(candidate))
                                {
                                    BlameHarmonyMethod(getPatchInfo, candidate, frameWeight, frameIndex,
                                        assemblyToMod, activeNonOfficial, scores, firstSeen);
                                }
                            }
                        }
                    }
                    frameIndex++;
                }
                if (scores.Count == 0)
                {
                    return null;
                }
                return scores.Keys
                    .OrderByDescending(k => scores[k])
                    .ThenBy(k => firstSeen[k])
                    .ThenBy(k => k, StringComparer.Ordinal)
                    .ToList();
            }
            catch (Exception)
            {
                return null;
            }
        }

        public static void Emit(string kind, string text, int repeats)
        {
            Emit(kind, text, repeats, null);
        }

        public static void Emit(string kind, string text, int repeats, IList<string> suspectPackageIds)
        {
            if (!Active)
            {
                return;
            }
            var line = new StringBuilder("{\"event\":\"").Append(kind).Append('"');
            if (text != null)
            {
                line.Append(",\"text\":");
                AppendJsonString(line, text);
            }
            if (repeats > 1)
            {
                line.Append(",\"repeats\":").Append(repeats);
            }
            if (suspectPackageIds != null && suspectPackageIds.Count > 0)
            {
                line.Append(",\"suspect_package_ids\":[");
                for (int i = 0; i < suspectPackageIds.Count; i++)
                {
                    if (i > 0)
                    {
                        line.Append(',');
                    }
                    AppendJsonString(line, suspectPackageIds[i]);
                }
                line.Append(']');
            }
            line.Append("}\n");
            lock (Gate)
            {
                try
                {
                    if (events == null)
                    {
                        var stream = new FileStream(EventsPath, FileMode.Append, FileAccess.Write,
                            FileShare.ReadWrite | FileShare.Delete);
                        events = new StreamWriter(stream, new UTF8Encoding(false)) { AutoFlush = true };
                    }
                    events.Write(line.ToString());
                }
                catch (Exception)
                {
                    // Nowhere left to report this; rimbisect notices the missing events.
                    events = null;
                }
            }
        }

        private static void AppendJsonString(StringBuilder sb, string value)
        {
            sb.Append('"');
            foreach (char c in value)
            {
                switch (c)
                {
                    case '"': sb.Append("\\\""); break;
                    case '\\': sb.Append("\\\\"); break;
                    case '\n': sb.Append("\\n"); break;
                    case '\r': sb.Append("\\r"); break;
                    case '\t': sb.Append("\\t"); break;
                    default:
                        if (c < ' ')
                        {
                            sb.Append("\\u").Append(((int)c).ToString("x4"));
                        }
                        else
                        {
                            sb.Append(c);
                        }
                        break;
                }
            }
            sb.Append('"');
        }
    }

    public class ProbeMod : Mod
    {
        public ProbeMod(ModContentPack content) : base(content)
        {
            Probe.Start();
        }
    }

    [StaticConstructorOnStartup]
    public static class ProbeLoaded
    {
        static ProbeLoaded()
        {
            Probe.staticsDone = true;
            Probe.Emit("loaded", null, 1);
        }
    }

    // A game component rather than a map component: a loaded save may have several maps, or
    // be looking at the world, and map components only update for the map on screen.
    public class ProbeGameComponent : GameComponent
    {
        private float readyAt = -1f;
        private int ticks;
        private bool done;
        private readonly HashSet<string> closed = new HashSet<string>();

        public ProbeGameComponent(Game game)
        {
        }

        public override void GameComponentTick()
        {
            if (readyAt >= 0f)
            {
                ticks++;
            }
        }

        // Settle is game time, since that is what mods' tick errors need, but at least five
        // seconds of real time for errors from drawing and updates. A game too slow to get
        // there still ends after three times as long in real time.
        public override void GameComponentUpdate()
        {
            Probe.Updated();
            // Also called at the main menu.
            if (!Probe.Active || done || Current.ProgramState != ProgramState.Playing)
            {
                return;
            }
            float now = Time.realtimeSinceStartup;
            if (readyAt < 0f)
            {
                readyAt = now;
                Log.Message("RIMBISECT_MAP_READY");
                Probe.Emit("map_ready", null, 1);
                return;
            }
            bool settled = ticks >= Probe.Settle * 60f && now - readyAt >= 5f;
            if (!settled && now - readyAt < Math.Max(60f, Probe.Settle * 3f))
            {
                KeepPlaying();
                return;
            }
            done = true;
            Log.Message("RIMBISECT_DONE");
            Probe.Emit("done", ticks.ToString(CultureInfo.InvariantCulture), 1);
            Root.Shutdown();
        }

        // Some mods open a window that pauses the game on a new colony, or start it paused,
        // and nobody is there to close it. Settle would then pass with no game time at all.
        // Superfast only gets the settle ticks done sooner; a slow list runs as fast as it can.
        private void KeepPlaying()
        {
            TickManager time = Find.TickManager;
            if (time.Paused)
            {
                foreach (Window window in Find.WindowStack.Windows.Where(w => w.forcePause).ToList())
                {
                    string name = window.GetType().FullName;
                    if (Find.WindowStack.TryRemove(window, false) && closed.Add(name))
                    {
                        Log.Message("RIMBISECT_CLOSED " + name);
                        Probe.Emit("closed", name, 1);
                    }
                }
            }
            if (time.CurTimeSpeed != TimeSpeed.Superfast)
            {
                time.CurTimeSpeed = TimeSpeed.Superfast;
            }
        }
    }
}
