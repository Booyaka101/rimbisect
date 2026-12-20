"""Narrow a failing mod list down to the mods the failure needs.

Every question is "does the error reproduce with these mods loaded?", answered by one
trial on the player's order filtered to the dependency closure of the set. Answers are
cached by the exact set of packageIds a trial loaded.

The search splits candidates into load-order halves. If a half fails on its own, it
recurses there. If the first half passes, the second half is assumed to fail and the
first trial inside it confirms or refutes that, which saves a trial per level for the
common single-culprit case. Never two assumptions in a row. If both halves pass alone,
the failure needs mods from both: it finds the needed part of the second half with all
of the first loaded, then the needed part of the first with only that loaded. The same
recursion handles three or more mods.

Once a cause is found, it is run alone to confirm it, and the list without it is run
once more. If that still fails, there is a second, independent cause, and the search goes
on in what is left.
"""

from __future__ import annotations

import json
import re
from collections.abc import Callable, Iterable
from pathlib import Path

from .errors import UserError
from .modlist import STEAM_POSTFIX, LoadOrder
from .signature import Criterion
from .trial import CRASH, FAIL, PASS, UNRESOLVED, Launcher, Trial


CRASHED_AGAIN = "crashed, again"
_TOKEN_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_.\-]{2,}")


def load_priors(path: Path) -> dict:
    """Load and validate a rimpatch --export-priors JSON file (schema_version 1)."""
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except OSError as exc:
        raise UserError(f"--priors {path}: could not read file ({exc})") from exc
    except ValueError as exc:
        raise UserError(f"--priors {path}: invalid JSON ({exc})") from exc
    if not isinstance(raw, dict):
        raise UserError(f"--priors {path}: expected a JSON object")
    version = raw.get("schema_version", 1)
    if version != 1:
        raise UserError(f"--priors {path}: unsupported schema_version {version!r} (expected 1)")
    return raw


def rank_suspects(
    candidates: Iterable[str],
    *,
    probe_suspects: Iterable[str] = (),
    priors: dict | None = None,
    error_texts: Iterable[str] = (),
) -> list[str]:
    """Combine Harmony stack-frame suspects and optional rimpatch priors into a ranked,
    deduplicated list of candidate packageIds."""
    cand_list = list(candidates)
    cand_set = set(cand_list)
    if not cand_set:
        return []

    by_base: dict[str, list[str]] = {}
    for pid in cand_list:
        by_base.setdefault(pid, []).append(pid)
        base = pid.removesuffix(STEAM_POSTFIX)
        if base != pid:
            by_base.setdefault(base, []).append(pid)

    ranked: list[str] = []
    seen: set[str] = set()

    def add(raw_pid: object) -> None:
        if not isinstance(raw_pid, str):
            return
        key = raw_pid.strip().lower()
        if not key:
            return
        for matched in by_base.get(key, ()):
            if matched in cand_set and matched not in seen:
                seen.add(matched)
                ranked.append(matched)

    # Tier 1: live Harmony / exception stack-frame blame from the probe.
    for pid in probe_suspects:
        add(pid)

    if not priors:
        return ranked

    # Tier 2: defs mentioned in the failing error text matched against rimpatch def_patchers / def_owners.
    def_patchers = priors.get("def_patchers") if isinstance(priors.get("def_patchers"), dict) else {}
    def_owners = priors.get("def_owners") if isinstance(priors.get("def_owners"), dict) else {}
    if (def_patchers or def_owners) and error_texts:
        tokens: set[str] = set()
        for text in error_texts:
            if text:
                tokens.update(_TOKEN_RE.findall(text))
        def_scores: dict[str, int] = {}
        first_seen: dict[str, int] = {}
        order_counter = 0
        for mapping, weight in ((def_patchers, 3), (def_owners, 2)):
            for def_name in sorted(tokens & mapping.keys()):
                owners = mapping.get(def_name)
                if not isinstance(owners, list):
                    continue
                for owner in owners:
                    if not isinstance(owner, str):
                        continue
                    key = owner.strip().lower()
                    if key not in by_base:
                        continue
                    def_scores[key] = def_scores.get(key, 0) + weight
                    if key not in first_seen:
                        first_seen[key] = order_counter
                        order_counter += 1
        for key in sorted(def_scores, key=lambda k: (-def_scores[k], first_seen[k], k)):
            add(key)

    # Tier 3: pre-ranked static suspects, finding counts, and duplicate-def owners from rimpatch.
    static_suspects = priors.get("suspect_package_ids")
    if isinstance(static_suspects, list):
        for pid in static_suspects:
            add(pid)
    finding_counts = priors.get("finding_counts")
    if isinstance(finding_counts, dict):
        ordered_findings = sorted(
            ((k, v) for k, v in finding_counts.items() if isinstance(k, str) and isinstance(v, (int, float)) and v > 0),
            key=lambda kv: (-kv[1], kv[0].lower()),
        )
        for pid, _count in ordered_findings:
            add(pid)
    dup_defs = priors.get("duplicate_defs")
    if isinstance(dup_defs, list):
        for entry in dup_defs:
            if isinstance(entry, dict) and isinstance(entry.get("owners"), list):
                for pid in entry["owners"]:
                    add(pid)

    return ranked


class _Unconfirmed(Exception):
    """An assumed-failing half turned out not to fail on its own."""


class Inconclusive(Exception):
    """The search cannot go on: a mod list gave no answer twice (a timeout, or mods the game
    did not load), or the mods it narrowed down to do not show the error on their own."""

    def __init__(self, message: str, advice: str, trial: Trial | None = None):
        super().__init__(message)
        self.advice = advice
        self.trial = trial


def run_answered(launcher: Launcher, mods: list[str], label: str, criterion: Criterion | None,
                 crash_is_fail: bool, log: Callable[[str], None]) -> Trial:
    """One trial, run again if it gave no answer, or crashed before the error could show.

    Big mod lists crash now and then for no reason that repeats; a crash that does repeat
    counts as not showing the error. Logs every trial but the one it returns.
    """
    outcomes: list[str] = []
    while True:
        trial = launcher.run(mods, label, criterion)
        outcomes.append(trial.outcome)
        if trial.outcome == UNRESOLVED:
            label = "no answer, again"
        elif trial.outcome == CRASH and not crash_is_fail and outcomes.count(CRASH) == 1:
            label = CRASHED_AGAIN
        else:
            return trial
        log(trial.line())
        if outcomes.count(UNRESOLVED) == 2:
            reason = trial.excerpt.splitlines()[0] if trial.excerpt else "no result"
            raise Inconclusive(f"trial {trial.number} gave no answer twice on the same {trial.mod_count} mods "
                               f"({reason})", f"Its mod list is in report.json and the game's log in {trial.log}; "
                               "if it timed out, a longer --timeout may get through", trial)


class Search:
    def __init__(self, order: LoadOrder, launcher: Launcher, criterion: Criterion, keep: Iterable[str],
                 repeats: int = 1, crash_is_fail: bool = False, log: Callable[[str], None] = print):
        self.order = order
        self.launcher = launcher
        self.criterion = criterion
        self.keep = set(keep)
        self.repeats = max(1, repeats)
        self.crash_is_fail = crash_is_fail
        self.log = log
        self.cache: dict[frozenset[str], bool] = {}
        self.seeded: set[frozenset[str]] = set()
        self.flaky: list[dict] = []
        self.saw_pass = False
        self.base_fails = False
        self.baseline: set[str] = set()
        self.groups: list[set[str]] = []
        # Mods taken out of the search, which no trial may load as an alternative dependency.
        self.excluded: set[str] = set()

    def _mods(self, ids: Iterable[str]) -> list[str]:
        return self.order.trial_list(set(ids) | self.keep, self.excluded)

    def _key(self, ids: Iterable[str]) -> frozenset[str]:
        return frozenset(self._mods(ids))

    def record(self, ids: Iterable[str], failed: bool) -> None:
        """Seed the cache with a result obtained elsewhere (the baseline)."""
        self.cache[self._key(ids)] = failed
        self._start_from(ids)
        self.saw_pass |= not failed

    def _start_from(self, ids: Iterable[str]) -> None:
        """The failing list a search starts from. Everything it finds rests on that one
        result, so it is checked again later, see _recheck_baseline."""
        self.baseline = set(ids)
        self.seeded.add(self._key(ids))

    def _unseed(self, ids: Iterable[str]) -> bool:
        """Forget a seeded result so the next fails() runs a trial; whether it was seeded."""
        key = self._key(ids)
        if key not in self.seeded:
            return False
        del self.cache[key]
        self.seeded.discard(key)
        return True

    def known(self, ids: Iterable[str]) -> bool | None:
        return self.cache.get(self._key(ids))

    def fails(self, ids: Iterable[str], label: str = "bisect") -> bool:
        mods = self._mods(ids)
        key = frozenset(mods)
        if key in self.cache:
            return self.cache[key]
        outcomes: list[bool] = []
        runs: list[Trial] = []
        # A reproduced error is conclusive; a pass is only trusted after every repeat.
        while len(outcomes) < self.repeats and not any(outcomes):
            trial = self._run(mods, label)
            failed = trial.outcome == FAIL or (self.crash_is_fail and trial.outcome == CRASH)
            outcomes.append(failed)
            runs.append(trial)
        failed = any(outcomes)
        if len(set(outcomes)) > 1:
            self.flaky.append({"mods": runs[0].mod_count, "trials": [t.number for t in runs],
                               "outcomes": [t.outcome for t in runs]})
            self.log(f"           flaky: the same {runs[0].mod_count} mods passed and then failed")
        self.cache[key] = failed
        # A crash says nothing about whether the error would have shown.
        self.saw_pass |= any(t.outcome == PASS for t in runs)
        return failed

    def _run(self, mods: list[str], label: str) -> Trial:
        trial = run_answered(self.launcher, mods, label, self.criterion, self.crash_is_fail, self.log)
        self.log(trial.line())
        return trial

    def find(self, candidates: list[str], fixed: set[str] | None = None, verified: bool = True) -> set[str]:
        """A small subset M of candidates with fails(fixed | M).

        Requires fails(fixed | candidates) (when verified) and not fails(fixed).
        """
        fixed = set(fixed or ())
        if len(candidates) == 1:
            if not verified and not self.fails(fixed | set(candidates)):
                raise _Unconfirmed
            return self._through_dependencies(candidates[0], fixed)
        half = len(candidates) // 2
        first, second = candidates[:half], candidates[half:]
        if self.fails(fixed | set(first)):
            return self.find(first, fixed)
        second_fails = self.known(fixed | set(second))
        if second_fails is None and verified:
            try:
                return self.find(second, fixed, verified=False)
            except _Unconfirmed:
                second_fails = self.known(fixed | set(second))
        if second_fails is None:
            second_fails = self.fails(fixed | set(second))
        if second_fails:
            return self.find(second, fixed)
        if not verified:
            raise _Unconfirmed
        if fixed:
            self._recheck_baseline()
        needed_second = self.find(second, fixed | set(first))
        needed_first = self.find(first, fixed | needed_second)
        return needed_first | needed_second

    def _recheck_baseline(self) -> None:
        """Three or more mods needed together is rare, and it is also what a baseline failure
        that does not repeat looks like, which would go on for many trials. Once per search,
        see that the full list still fails."""
        if self._unseed(self.baseline) and not self.fails(self.baseline, "first failing list again"):
            raise Inconclusive("the error did not show again on the list the search started from",
                               self._flaky_advice())

    def _flaky_advice(self) -> str:
        more = self.repeats + 2
        return f"It may not show up every time; --repeats {more} runs each passing list up to {more} times"

    def _minimal(self, found: set[str]) -> set[str]:
        """found without the mods the error turns out not to need, which a pass that should
        have been a failure leaves in. Such a pass is run again rather than trusted."""
        for pid in [p for p in self.order.order if p in found]:
            rest = found - {pid}
            if not rest or self._key(rest) == self._key(found):
                continue
            if self.known(rest) is False:
                del self.cache[self._key(rest)]
            if self.fails(rest, "without one culprit"):
                found = rest
        return found

    def _through_dependencies(self, pid: str, fixed: set[str]) -> set[str]:
        """A culprit that only failed together with the dependencies it pulled in may be
        innocent: check whether those dependencies fail without it."""
        already = self.order.closure(fixed | self.keep, self.excluded)
        pulled = [d for d in self.order.order if d in self.order.closure({pid}, self.excluded) - already - {pid}]
        # Dependencies that need pid back (a cycle) cannot be tried without it.
        if pulled and pid not in self.order.closure(pulled, self.excluded) \
                and self.fails(fixed | set(pulled), "dependency check"):
            return self.find(pulled, fixed)
        return {pid}

    def _try_suspects(self, candidates: list[str], suspects: Iterable[str] | None) -> set[str] | None:
        """Probe top ranked suspect subsets before blind binary halving.

        Returns a failing subset (narrowed through find()) if a suspect prefix reproduces
        the error, or None to fall back to binary halving over candidates.
        """
        if not suspects or len(candidates) <= 1:
            return None
        cand_set = set(candidates)
        ranked: list[str] = []
        seen: set[str] = set()
        for pid in suspects:
            if pid in cand_set and pid not in seen:
                seen.add(pid)
                ranked.append(pid)
        if not ranked:
            return None

        probe_sizes: list[int] = [1]
        if len(ranked) > 1:
            k4 = min(len(ranked), 4)
            if k4 < len(candidates) and k4 not in probe_sizes:
                probe_sizes.append(k4)
        if len(ranked) > 4:
            k8 = min(len(ranked), 8)
            if k8 < len(candidates) // 2 and k8 not in probe_sizes:
                probe_sizes.append(k8)

        for k in probe_sizes:
            prefix = ranked[:k]
            label = "top suspect" if k == 1 else f"top {k} suspects"
            if self.fails(prefix, label):
                prefix_set = set(prefix)
                ordered_prefix = [pid for pid in candidates if pid in prefix_set]
                return self.find(ordered_prefix)
        return None

    def locate(
        self,
        candidates: list[str],
        changed: list[str] | None = None,
        suspects: Iterable[str] | None = None,
    ) -> set[str]:
        """Culprits among candidates; an empty set means the base list alone fails."""
        found: set[str] | None = None
        if changed:
            # Dropping a changed mod drops whatever depends on it too.
            removed = set(changed) | set(self.order.dependents(changed))
            unchanged = [c for c in candidates if c not in removed]
            recent = [c for c in candidates if c in removed]
            self.excluded |= removed
            without = self.fails(unchanged, "without changed mods")
            if without:
                self.log(f"the error reproduces without the {len(recent)} changed mods; searching the rest")
                self._start_from(unchanged)
                found = self._try_suspects(unchanged, suspects) if unchanged else set()
                if found is None:
                    found = self.find(unchanged) if unchanged else set()
            self.excluded -= removed
            # With the changed mods allowed again, one of them can come back in as an
            # alternative dependency of an unchanged mod; then the split does not hold.
            if not without and not self.fails(unchanged, "without changed mods"):
                self.log(f"the error needs at least one of the {len(recent)} changed mods")
                found = self.find(recent, set(unchanged))
                if unchanged and not self.fails(found, "changed mods alone"):
                    found |= self.find(unchanged, found)
        if found is None:
            found = self._try_suspects(candidates, suspects)
        if found is None:
            found = self.find(candidates) if candidates else set()
        if not self.saw_pass and self.fails(set(), "base game only"):
            return set()
        if len(found) > 1:
            found = self._minimal(found)
        # Every mod is needed, which rests on the baseline alone; see that it fails again.
        self._unseed(found)
        if found and not self.fails(found, "culprits alone"):
            names = self.order.written([pid for pid in self.order.order if pid in found])
            raise Inconclusive(f"the mods the search narrowed down to ({', '.join(names[:5])}"
                               f"{', ...' if len(names) > 5 else ''}) do not show the error on their own",
                               self._flaky_advice())
        return found

    def locate_all(
        self,
        candidates: list[str],
        changed: list[str] | None = None,
        suspects: Iterable[str] | None = None,
    ) -> list[set[str]]:
        """Every independent cause among candidates, as one set of culprits each. When the
        kept mods alone fail, base_fails is set and the causes found before that are returned."""
        groups = self.groups
        suspect_list = list(suspects) if suspects else None
        while True:
            found = self.locate(candidates, changed, suspects=suspect_list)
            if not found:
                self.base_fails = True
                return groups
            groups.append(found)
            self.excluded |= found
            self.excluded |= set(self.order.dependents(self.excluded))
            candidates = [c for c in candidates if c not in self.excluded]
            if not self.fails(candidates, "without the culprits"):
                return groups
            self._start_from(candidates)
            self.log(f"the error still happens without {', '.join(sorted(found))}; searching the rest")
            changed = None
