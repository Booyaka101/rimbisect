import json
import sys
from dataclasses import dataclass
from pathlib import Path

import pytest

from fakegame import CRITERION, ERROR, FakeGame, make_order, write_mod
from rimbisect import cli
from rimbisect.errors import UserError
from rimbisect.install import Game
from rimbisect.modlist import (
    CORE,
    PROBE_ID,
    ModsConfig,
    apply_load_after,
    debug_load_order,
    format_load_after_xml,
)
from rimbisect.search import Search, load_priors, rank_suspects
from rimbisect.trial import FAIL, PASS, GameLauncher, Trial

FAKE = Path(__file__).with_name("fake_rimworld.py")


@dataclass(frozen=True)
class BatchGame(Game):
    @property
    def exe(self) -> Path:
        return self.root / "RimWorldWin64.bat"


def test_probe_suspect_package_ids_parsed_and_filtered_by_criterion(tmp_path, monkeypatch):
    root = tmp_path / "RimWorld"
    root.mkdir()
    (root / "RimWorldWin64.bat").write_text(f'@"{sys.executable}" "{FAKE}" %*\n')
    real = tmp_path / "Config"
    real.mkdir()
    (real / "Prefs.xml").write_text("<PrefsData />")
    monkeypatch.setenv("FAKE_PID_FILE", str(tmp_path / "pid"))
    monkeypatch.setenv("FAKE_SCENARIO", "harmony_blame")
    (tmp_path / "run").mkdir()
    launcher = GameLauncher(
        BatchGame(root, "1.6.4871 rev590"),
        ModsConfig("1.6.4871 rev590", [], []),
        tmp_path / "run",
        real,
        settle=1,
        timeout=20,
        poll=0.05,
        log=lambda _: None,
    )
    trial = launcher.run([CORE, "author.culprit", "author.secondary", PROBE_ID], "baseline", CRITERION)
    assert trial.outcome == FAIL
    assert trial.suspect_package_ids == ["author.culprit", "author.secondary"]
    assert trial.suspects_for(CRITERION) == ["author.culprit", "author.secondary"]
    assert "author.unrelated" not in trial.suspects_for(CRITERION)


def test_suspects_for_selects_matching_signature_when_baseline_had_no_criterion():
    trial = Trial(
        1,
        "baseline",
        [CORE, "m01", "m02", PROBE_ID],
        PASS,
        errors=[("Other error", 1), (ERROR, 1)],
        suspect_package_ids=["m01", "m02"],
        error_suspects={CRITERION.signature: ["m02"]},
    )
    assert trial.suspects_for(CRITERION) == ["m02"]
    assert trial.suspects_for(None) == ["m01", "m02"]


def _run_search(rule, n=64, deps=None, suspects=None, changed=None):
    order = make_order(n, deps or {})
    game = FakeGame(order, rule)
    search = Search(order, game, CRITERION, keep={CORE}, log=lambda _: None)
    candidates = [pid for pid in order.order if pid != CORE]
    search.record(candidates, True)
    found = search.locate(candidates, changed=changed, suspects=suspects)
    return found, game


def test_harmony_suspect_rank_1_dramatically_reduces_trials():
    blind_found, blind_game = _run_search(lambda mods: "m33" in mods)
    guided_found, guided_game = _run_search(lambda mods: "m33" in mods, suspects=["m33", "m10", "m20"])
    assert blind_found == guided_found == {"m33"}
    assert len(guided_game.runs) <= 2
    assert len(guided_game.runs) < len(blind_game.runs)


def test_harmony_suspect_rank_3_reduces_trials():
    blind_found, blind_game = _run_search(lambda mods: "m47" in mods)
    guided_found, guided_game = _run_search(
        lambda mods: "m47" in mods,
        suspects=["m01", "m02", "m47", "m04"],
    )
    assert blind_found == guided_found == {"m47"}
    assert len(guided_game.runs) < len(blind_game.runs)


def test_two_mod_interaction_in_top_suspects_reduces_trials():
    pair = {"m12", "m40"}
    blind_found, blind_game = _run_search(lambda mods: pair <= mods)
    guided_found, guided_game = _run_search(
        lambda mods: pair <= mods,
        suspects=["m03", "m12", "m40", "m51"],
    )
    assert blind_found == guided_found == pair
    assert len(guided_game.runs) <= 12
    assert len(guided_game.runs) <= len(blind_game.runs) - 5


def test_wrong_suspects_fall_back_to_binary_halving_with_zero_regression():
    found, game = _run_search(
        lambda mods: "m55" in mods,
        suspects=["m01", "m02", "m03", "m04"],
    )
    assert found == {"m55"}
    # Worst-case overhead is bounded (2 suspect probes + normal halving).
    assert len(game.runs) <= 12


def test_base_game_failure_never_blames_top_suspect():
    found, game = _run_search(lambda mods: True, suspects=["m33", "m10"])
    assert found == set()
    assert game.runs[-1] == [CORE, PROBE_ID]


def test_dependency_culprit_still_blamed_when_dependent_is_top_suspect():
    # m10 depends on m05; m05 is the true culprit even though m10 is suspect #1.
    found, _ = _run_search(lambda mods: "m05" in mods, deps={"m10": ["m05"]}, suspects=["m10"])
    assert found == {"m05"}


def test_locate_all_uses_suspects_across_multiple_independent_causes():
    order = make_order(64)
    rule = lambda mods: "m19" in mods or "m52" in mods  # noqa: E731
    blind_game = FakeGame(order, rule)
    blind_search = Search(order, blind_game, CRITERION, keep={CORE}, log=lambda _: None)
    blind_search.record(order.order[1:], True)
    blind_causes = blind_search.locate_all(order.order[1:])

    guided_game = FakeGame(order, rule)
    guided_search = Search(order, guided_game, CRITERION, keep={CORE}, log=lambda _: None)
    guided_search.record(order.order[1:], True)
    guided_causes = guided_search.locate_all(order.order[1:], suspects=["m19", "m52"])

    assert sorted(map(sorted, blind_causes)) == sorted(map(sorted, guided_causes)) == [["m19"], ["m52"]]
    assert len(guided_game.runs) < len(blind_game.runs)


def test_load_priors_and_rank_suspects_tier_order(tmp_path):
    priors_path = tmp_path / "priors.json"
    priors_payload = {
        "schema_version": 1,
        "producer": "rimpatch",
        "game_version": "1.6",
        "mods": [CORE, "m01", "m02", "m03_steam", "m04", "m05"],
        "def_owners": {"Widget_12": ["m02"]},
        "def_patchers": {"Widget_12": ["m03"]},
        "finding_counts": {"m04": 3},
        "duplicate_defs": [{"def_type": "ThingDef", "def_name": "Dup", "owners": ["m05"]}],
        "suspect_package_ids": ["m04", "m05"],
    }
    priors_path.write_text(json.dumps(priors_payload), encoding="utf-8")
    priors = load_priors(priors_path)

    ranked = rank_suspects(
        ["m01", "m02", "m03_steam", "m04", "m05"],
        probe_suspects=["m01"],
        priors=priors,
        error_texts=[ERROR],
    )
    # Tier 1: m01 (probe); Tier 2: m03_steam (patcher of Widget_12, weight 3), m02 (owner, weight 2);
    # Tier 3: m04 (static suspect/finding), m05 (duplicate def).
    assert ranked == ["m01", "m03_steam", "m02", "m04", "m05"]


def test_load_priors_rejects_bad_files(tmp_path):
    with pytest.raises(UserError, match="could not read"):
        load_priors(tmp_path / "missing.json")
    bad = tmp_path / "bad.json"
    bad.write_text("{not json", encoding="utf-8")
    with pytest.raises(UserError, match="invalid JSON"):
        load_priors(bad)
    wrong_ver = tmp_path / "v2.json"
    wrong_ver.write_text(json.dumps({"schema_version": 2}), encoding="utf-8")
    with pytest.raises(UserError, match="unsupported schema_version"):
        load_priors(wrong_ver)


def test_topo_ddmin_two_mod_order_fix():
    order = make_order(6)
    # Fails iff m01 loads before m04.
    fix = debug_load_order(
        order,
        {"m01", "m04"},
        lambda mods: mods.index("m01") < mods.index("m04"),
        keep={CORE},
    )
    assert fix is not None
    assert fix.failing_order == ["m01", "m04"]
    assert fix.passing_order == ["m04", "m01"]
    assert fix.rules == [("m01", "m04")]
    assert fix.trials == 1
    assert "<loadAfter>\n  <li>m04</li>\n</loadAfter>" in fix.xml


def test_topo_ddmin_three_mod_reduces_to_minimal_single_rule():
    order = make_order(6)
    # Original order: m01, m02, m03. Fails iff m01 loads before m03 (m02 position is irrelevant).
    fix = debug_load_order(
        order,
        {"m01", "m02", "m03"},
        lambda mods: mods.index("m01") < mods.index("m03"),
        keep={CORE},
    )
    assert fix is not None
    assert fix.rules == [("m01", "m03")]
    assert fix.passing_order.index("m03") < fix.passing_order.index("m01")
    # Applying the emitted minimal rule to the failing order produces a passing order.
    applied = apply_load_after(fix.failing_order, fix.rules)
    assert applied is not None and applied.index("m03") < applied.index("m01")


def test_topo_ddmin_four_mod_emits_two_minimal_rules():
    order = make_order(6)
    # Fails unless BOTH m01 loads after m02 AND m03 loads after m04.
    def fails(mods):
        return mods.index("m01") < mods.index("m02") or mods.index("m03") < mods.index("m04")

    fix = debug_load_order(order, {"m01", "m02", "m03", "m04"}, fails, keep={CORE})
    assert fix is not None
    assert set(fix.rules) == {("m01", "m02"), ("m03", "m04")}
    assert not fails(fix.passing_order)
    assert "<li>m02</li>" in fix.xml and "<li>m04</li>" in fix.xml


def test_topo_ddmin_respects_hard_dependencies_and_bounds():
    # m02 depends on m01, so m02 cannot move before m01; only swap is order-independent -> None.
    order = make_order(6, deps={"m02": ["m01"]})
    fix = debug_load_order(
        order,
        {"m01", "m02"},
        lambda mods: mods.index("m01") < mods.index("m02"),
        keep={CORE},
    )
    assert fix is None

    # Order-independent failure returns None.
    order2 = make_order(6)
    assert debug_load_order(order2, {"m01", "m02"}, lambda mods: True, keep={CORE}) is None
    # Subset size < 2 or > 4 returns None immediately.
    calls = []
    assert debug_load_order(order2, {"m01"}, lambda mods: calls.append(mods) or True) is None
    assert debug_load_order(order2, {"m00", "m01", "m02", "m03", "m04"}, lambda mods: calls.append(mods) or True) is None
    assert calls == []
    # Cycle returns None from apply_load_after.
    assert apply_load_after(["a", "b"], [("a", "b"), ("b", "a")]) is None
    assert "<loadAfter>" in format_load_after_xml([("a", "b")], {"a": "Author.A", "b": "Author.B"})


def test_cli_priors_and_check_order_end_to_end(tmp_path, monkeypatch, capsys):
    root = tmp_path / "RimWorld"
    root.mkdir()
    (root / "RimWorldWin64.exe").write_bytes(b"")
    (root / "Version.txt").write_text("1.6.4871 rev590")
    write_mod(root / "Data" / "Core", "Ludeon.RimWorld")
    ids = [f"m{i:02d}" for i in range(16)]
    for pid in ids:
        write_mod(root / "Mods" / pid, pid)
    config_dir = tmp_path / "Config"
    config_dir.mkdir()
    (config_dir / "Prefs.xml").write_text("<PrefsData />")
    items = "".join(f"<li>{pid}</li>" for pid in ["Ludeon.RimWorld", *ids])
    (config_dir / "ModsConfig.xml").write_text(
        f"<ModsConfigData><version>1.6</version><activeMods>{items}</activeMods>"
        "<knownExpansions /></ModsConfigData>"
    )

    class OrderedFakeGame(FakeGame):
        def run(self, mods, label, criterion):
            # Allow reordered lists during load order swap trials.
            self.runs.append(list(mods))
            hit = self.rule(mods)
            errors = [(ERROR, 1)] if hit else []
            failed = criterion is not None and any(criterion.error_matches(text) for text, _ in errors)
            self.numbered += 1
            trial = Trial(self.numbered, label, list(mods), FAIL if failed else PASS, 1.0, errors=errors)
            self.trials.append(trial)
            return trial

    # Order-dependent failure: fails iff both m04 and m13 are loaded AND m04 precedes m13.
    def order_rule(mods):
        return "m04" in mods and "m13" in mods and mods.index("m04") < mods.index("m13")

    def launcher(game, config, run_dir, real_config_dir, **kwargs):
        fake = OrderedFakeGame(None, order_rule)
        fake.savedata = run_dir / "savedata"
        (fake.savedata / "Config").mkdir(parents=True)
        return fake

    monkeypatch.setattr(cli, "GameLauncher", launcher)
    monkeypatch.setattr(cli, "default_config_dir", lambda: config_dir)
    monkeypatch.setattr(cli, "process_running", lambda image: image == "steam.exe")

    priors_file = tmp_path / "priors.json"
    priors_file.write_text(
        json.dumps({
            "schema_version": 1,
            "producer": "rimpatch",
            "def_patchers": {"Widget_12": ["m04", "m13"]},
            "suspect_package_ids": ["m04", "m13"],
        }),
        encoding="utf-8",
    )

    work = tmp_path / "work"
    rc = cli.main([
        "bisect", "--game", str(root), "--workdir", str(work),
        "--match", "cross-reference", "--priors", str(priors_file), "--check-order",
    ])
    assert rc == 0
    out = capsys.readouterr().out
    assert "LOAD ORDER FIX" in out
    assert "<li>m13</li>" in out
    run_dir = sorted((work / "runs").iterdir())[-1]
    data = json.loads((run_dir / "report.json").read_text(encoding="utf-8"))
    assert [c["packageId"] for c in data["culprits"]] == ["m04", "m13"]
    assert data["suspects"] == ["m04", "m13"]
    assert len(data["orderFixes"]) == 1
    assert data["orderFixes"][0]["rules"] == [{"mod": "m04", "loadAfter": "m13"}]
    # Prior-guided search found the pair + checked order in far fewer trials than blind search.
    assert len(data["trials"]) <= 10
