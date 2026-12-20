"""Installed mods, the player's load order, and dependency-safe subsets of it."""

from __future__ import annotations

import heapq
import os
from collections import deque
from collections.abc import Callable, Iterable
from dataclasses import dataclass, field
from pathlib import Path
from xml.sax.saxutils import escape

from lxml import etree

from .about import Dependency, Mod, parse_about
from .errors import UserError
from .install import Game

CORE = "ludeon.rimworld"
PROBE_ID = "rimbisect.probe"
PROBE_FOLDER = "rimbisect-probe"
STEAM_POSTFIX = "_steam"


def _read(folder: Path, version: str, warnings: list[str], **kwargs) -> Mod | None:
    try:
        mod = parse_about(folder / "About" / "About.xml", version, **kwargs)
    except OSError as exc:
        warnings.append(f"skipped {folder}: could not read About.xml ({exc})")
        return None
    if mod.problem:
        warnings.append(f"{folder}: {mod.problem}; the game calls it {mod.package_id}, and so does rimbisect")
    return mod


def _subfolders(path: Path | None) -> list[Path]:
    if path is None or not path.is_dir():
        return []
    return sorted((p for p in path.iterdir() if p.is_dir()), key=lambda p: p.name.lower())


def _twice(package_id: str, first: Path, second: Path) -> str:
    return (f"{package_id} is installed twice ({first} and {second}); "
            "the game ignores the second copy and so does rimbisect")


def scan_mods(game: Game, warnings: list[str]) -> dict[str, Mod]:
    """Every installed mod by lowercased packageId, the way the game indexes them.

    Local copies win over workshop copies of the same packageId; the game then gives the
    workshop copy a "_steam" postfix, and so do we. A second copy from the same place is
    ignored.
    """
    version = game.short_version
    mods: dict[str, Mod] = {}
    workshop: dict[str, Path] = {}
    for folder in _subfolders(game.data_dir):
        mod = _read(folder, version, warnings, official=True)
        if mod:
            mods[mod.package_id] = mod
    for folder in _subfolders(game.mods_dir):
        if folder.name == PROBE_FOLDER:
            continue
        mod = _read(folder, version, warnings)
        if mod is None:
            continue
        if mod.package_id in mods:
            warnings.append(_twice(mod.package_id, mods[mod.package_id].folder, folder))
            continue
        mods[mod.package_id] = mod
    for folder in _subfolders(game.workshop_dir):
        mod = _read(folder, version, warnings, workshop_id=folder.name)
        if mod is None:
            continue
        if mod.package_id in workshop:
            warnings.append(_twice(mod.package_id, workshop[mod.package_id], folder))
            continue
        workshop[mod.package_id] = folder
        if mod.package_id in mods:
            local = mods[mod.package_id]
            warnings.append(f"{mod.package_id} is both a local mod ({local.folder}) and a workshop mod ({folder}); "
                            f"the local copy is {mod.package_id}, the workshop copy {mod.package_id}{STEAM_POSTFIX}")
            mod.package_id += STEAM_POSTFIX
        mods[mod.package_id] = mod
    return mods


@dataclass
class ModsConfig:
    version: str
    active: list[str]  # as written in the file, original case
    known_expansions: list[str]

    def to_xml(self, active: list[str] | None = None) -> str:
        def items(values: list[str]) -> str:
            return "".join(f"    <li>{escape(v)}</li>\n" for v in values)

        return (
            '<?xml version="1.0" encoding="utf-8"?>\n'
            "<ModsConfigData>\n"
            f"  <version>{escape(self.version)}</version>\n"
            f"  <activeMods>\n{items(self.active if active is None else active)}  </activeMods>\n"
            f"  <knownExpansions>\n{items(self.known_expansions)}  </knownExpansions>\n"
            "</ModsConfigData>\n"
        )


def read_mods_config(path: Path) -> ModsConfig:
    if not path.is_file():
        raise UserError(f"no ModsConfig.xml at {path}. Start RimWorld once and quit from the main menu "
                        "so it writes one, or pass the right file with --config.")
    try:
        root = etree.parse(str(path), etree.XMLParser(recover=True)).getroot()
    except (OSError, etree.XMLSyntaxError) as exc:
        raise UserError(f"could not read {path}: {exc}. If it is the game's own, start RimWorld once "
                        "and quit from the main menu so it is written again.") from exc
    if root is None or root.find("activeMods") is None:
        raise UserError(f"{path} has no <activeMods> list; is it a ModsConfig.xml? If it is the game's "
                        "own, start RimWorld once and quit from the main menu so it is written again.")

    def items(tag: str) -> list[str]:
        holder = root.find(tag)
        if holder is None:
            return []
        return [li.text.strip() for li in holder.findall("li") if li.text and li.text.strip()]

    return ModsConfig((root.findtext("version") or "").strip(), items("activeMods"), items("knownExpansions"))


def folder_mtime(folder: Path) -> float:
    """Newest modification time of anything in the folder. A folder's own mtime misses
    edits to files nested below it, which is where a workshop update lands."""
    newest = 0.0
    for current, _dirs, files in os.walk(folder):
        try:
            newest = max(newest, os.stat(current).st_mtime)
        except OSError:
            pass
        for name in files:
            try:
                newest = max(newest, os.stat(os.path.join(current, name)).st_mtime)
            except OSError:
                pass
    return newest


@dataclass
class LoadOrder:
    """The player's active mods, in order, restricted to what is installed."""

    config: ModsConfig
    mods: dict[str, Mod]
    order: list[str] = field(default_factory=list)  # lowercased ids, player's order
    spelling: dict[str, str] = field(default_factory=dict)  # lowercased id -> as written
    warnings: list[str] = field(default_factory=list)
    by_base_id: dict[str, list[str]] = field(default_factory=dict)  # packageId without "_steam" -> active ids

    @classmethod
    def build(cls, config: ModsConfig, mods: dict[str, Mod], warnings: list[str]) -> LoadOrder:
        lo = cls(config, mods, warnings=warnings)
        for entry in config.active:
            key = entry.lower()
            # Left behind when a local copy is removed; the game then falls back to the id without it.
            if key not in mods and key.removesuffix(STEAM_POSTFIX) in mods:
                key = key.removesuffix(STEAM_POSTFIX)
            if key == PROBE_ID or key in lo.spelling:
                continue
            if key not in mods:
                warnings.append(f"{entry} is in the active list but not installed; the game skips it and so does rimbisect")
                continue
            lo.order.append(key)
            lo.spelling[key] = entry
        if CORE not in lo.spelling:
            raise UserError("the active mod list does not include Core (ludeon.rimworld); "
                            "enable Core in the game's mod manager first")
        for pid in lo.order:
            base = pid.removesuffix(STEAM_POSTFIX)
            if base not in mods:
                base = pid
            lo.by_base_id.setdefault(base, []).append(pid)
        for pid in lo.order:
            for dep in mods[pid].dependencies:
                if not lo.providers(dep):
                    warnings.append(f"{mods[pid].name} ({pid}) needs {dep.name or dep.package_id} ({dep.package_id}), "
                                    "which is not in the active list; rimbisect will not add it")
            for other in mods[pid].incompatible_with:
                for active in lo.by_base_id.get(other, ()):
                    warnings.append(f"{mods[pid].name} ({pid}) says it is incompatible with "
                                    f"{mods[active].name} ({active}), and both are active")
        return lo

    def providers(self, dep: Dependency) -> list[str]:
        """Active mods that satisfy dep. Like the game, a workshop copy renamed with the
        "_steam" postfix still counts as the mod it is a copy of."""
        return [pid for option in (dep.package_id, *dep.alternatives) for pid in self.by_base_id.get(option, ())]

    def closure(self, ids, excluded=frozenset()) -> set[str]:
        """ids plus their hard dependencies, transitively, taken from the active list only.

        Every active alternative comes along, not just one: picking one would make the
        closure of a union differ from the union of closures, and the search relies on it
        not doing that. Alternatives in excluded are left out while another one is there.
        """
        out = {i for i in ids if i in self.spelling}
        stack = list(out)
        while stack:
            for dep in self.mods[stack.pop()].dependencies:
                options = self.providers(dep)
                for pid in [p for p in options if p not in excluded] or options:
                    if pid not in out:
                        out.add(pid)
                        stack.append(pid)
        return out

    def dependents(self, ids) -> list[str]:
        """Active mods that stop loading if ids are removed, in load order."""
        gone = set(ids)
        changed = True
        while changed:
            changed = False
            remaining = set(self.order) - gone
            for pid in self.order:
                if pid in gone:
                    continue
                for dep in self.mods[pid].dependencies:
                    options = self.providers(dep)
                    if options and not remaining.intersection(options):
                        gone.add(pid)
                        changed = True
                        break
        return [pid for pid in self.order if pid in gone and pid not in set(ids)]

    def official(self) -> list[str]:
        return [pid for pid in self.order if self.mods[pid].official]

    def trial_list(self, ids, excluded=frozenset()) -> list[str]:
        """Player's order filtered to closure(ids, excluded), with the probe last."""
        keep = self.closure(ids, excluded)
        return [pid for pid in self.order if pid in keep] + [PROBE_ID]

    def reordered_trial_list(self, ids, subset_order: list[str], excluded=frozenset()) -> list[str]:
        """Like trial_list(ids, excluded), reordering only the mods named in subset_order."""
        base = self.trial_list(ids, excluded)
        subset_set = set(subset_order)
        ordered_subset = [pid for pid in subset_order if pid in subset_set and pid in set(base[:-1])]
        positions = [i for i, pid in enumerate(base[:-1]) if pid in subset_set]
        if len(positions) != len(ordered_subset):
            return base
        result = list(base)
        for idx, pid in zip(positions, ordered_subset):
            result[idx] = pid
        return result

    def written(self, ids: list[str]) -> list[str]:
        return [self.spelling.get(pid, pid) for pid in ids]

    def fixed_config(self, remove) -> str:
        gone = {entry.lower() for entry in self.written(remove)}
        return self.config.to_xml([entry for entry in self.config.active if entry.lower() not in gone])


@dataclass(frozen=True)
class OrderFix:
    """Minimal loadAfter rules that turn an order-dependent failing subset into a passing order."""

    failing_order: list[str]
    passing_order: list[str]
    rules: list[tuple[str, str]]  # (mod, load_after_mod)
    xml: str
    trials: int


def apply_load_after(base_order: list[str], rules: Iterable[tuple[str, str]]) -> list[str] | None:
    """Apply (mod, after_mod) loadAfter constraints to base_order, keeping items as close to
    base_order as possible. Returns None if the constraints form a cycle."""
    index = {pid: i for i, pid in enumerate(base_order)}
    succ: dict[str, set[str]] = {pid: set() for pid in base_order}
    indegree: dict[str, int] = {pid: 0 for pid in base_order}
    for mod, after_mod in rules:
        if mod not in index or after_mod not in index or mod == after_mod:
            continue
        if mod not in succ[after_mod]:
            succ[after_mod].add(mod)
            indegree[mod] += 1
    ready: list[tuple[int, str]] = [(index[pid], pid) for pid in base_order if indegree[pid] == 0]
    heapq.heapify(ready)
    result: list[str] = []
    while ready:
        _, current = heapq.heappop(ready)
        result.append(current)
        for nxt in succ[current]:
            indegree[nxt] -= 1
            if indegree[nxt] == 0:
                heapq.heappush(ready, (index[nxt], nxt))
    return result if len(result) == len(base_order) else None


def format_load_after_xml(rules: Iterable[tuple[str, str]], spelling: dict[str, str] | None = None) -> str:
    """Render minimal About.xml <loadAfter> snippets grouped by target mod."""
    spell = spelling or {}
    grouped: dict[str, list[str]] = {}
    for mod, after_mod in rules:
        targets = grouped.setdefault(mod, [])
        if after_mod not in targets:
            targets.append(after_mod)
    blocks: list[str] = []
    for mod in sorted(grouped):
        mod_label = spell.get(mod, mod)
        items = "".join(f"  <li>{escape(spell.get(dep, dep))}</li>\n" for dep in grouped[mod])
        blocks.append(f"<!-- About/About.xml for {mod_label} -->\n<loadAfter>\n{items}</loadAfter>")
    return "\n".join(blocks)


def _internal_dep_edges(order: LoadOrder, subset: list[str]) -> set[tuple[str, str]]:
    """Hard dependency pairs (mod, required_dep) strictly inside subset."""
    subset_set = set(subset)
    edges: set[tuple[str, str]] = set()
    for pid in subset:
        mod = order.mods.get(pid)
        if mod is None:
            continue
        for dep in mod.dependencies:
            providers = order.providers(dep)
            # Only enforce when every active provider of this dependency is inside subset.
            if providers and set(providers) <= subset_set and len(providers) == 1 and providers[0] != pid:
                edges.add((pid, providers[0]))
    return edges


def _respects_edges(perm: tuple[str, ...], edges: set[tuple[str, str]]) -> bool:
    pos = {pid: i for i, pid in enumerate(perm)}
    return all(pos[dep] < pos[mod] for mod, dep in edges if mod in pos and dep in pos)


def debug_load_order(
    order: LoadOrder,
    subset: Iterable[str],
    fails_order: Callable[[list[str]], bool],
    *,
    keep: Iterable[str] = (),
    excluded=frozenset(),
    max_subset: int = 4,
) -> OrderFix | None:
    """Topological swap delta-debugger on failing subsets |S| <= max_subset.

    Searches permutations of subset by ascending Kendall tau distance (adjacent swaps)
    to find a passing load order, then delta-debugs the resulting pairwise inversions to
    a 1-minimal set of <loadAfter> XML rules. Returns None if |S| < 2, |S| > max_subset,
    or every valid permutation still fails.
    """
    subset_set = set(subset)
    orig = [pid for pid in order.order if pid in subset_set]
    if len(orig) < 2 or len(orig) > max_subset:
        return None
    dep_edges = _internal_dep_edges(order, orig)
    ids = set(orig) | set(keep)
    cache: dict[tuple[str, ...], bool] = {tuple(orig): True}
    trials = 0

    def fails(perm: tuple[str, ...]) -> bool:
        nonlocal trials
        if perm in cache:
            return cache[perm]
        trials += 1
        result = bool(fails_order(order.reordered_trial_list(ids, list(perm), excluded)))
        cache[perm] = result
        return result

    # Phase 1: BFS over adjacent swaps to find a minimum-swap passing order.
    start = tuple(orig)
    visited: set[tuple[str, ...]] = {start}
    queue: deque[tuple[str, ...]] = deque([start])
    passing: tuple[str, ...] | None = None
    while queue and passing is None:
        current = queue.popleft()
        for i in range(len(current) - 1):
            swapped = list(current)
            swapped[i], swapped[i + 1] = swapped[i + 1], swapped[i]
            nxt = tuple(swapped)
            if nxt in visited or not _respects_edges(nxt, dep_edges):
                continue
            visited.add(nxt)
            if not fails(nxt):
                passing = nxt
                break
            queue.append(nxt)

    if passing is None:
        return None

    # Phase 2: Extract inversions (a before b in orig, a after b in passing => a loadAfter b)
    # and delta-debug to a 1-minimal rule set.
    rules: list[tuple[str, str]] = [
        (a, b)
        for i, a in enumerate(orig)
        for b in orig[i + 1 :]
        if passing.index(a) > passing.index(b)
    ]
    changed = True
    while changed and len(rules) > 1:
        changed = False
        for idx in range(len(rules)):
            reduced = rules[:idx] + rules[idx + 1 :]
            candidate = apply_load_after(orig, reduced)
            if candidate is None:
                continue
            perm = tuple(candidate)
            if not _respects_edges(perm, dep_edges):
                continue
            if not fails(perm):
                rules = reduced
                passing = perm
                changed = True
                break

    xml = format_load_after_xml(rules, order.spelling)
    return OrderFix(
        failing_order=orig,
        passing_order=list(passing),
        rules=rules,
        xml=xml,
        trials=trials,
    )
