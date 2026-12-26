#!/usr/bin/env python3
"""1.10.0: what agents get through MCP must not depend on the UI language.

Runs `cargo test --test agent --test agent_en` with DBC_AGENT_DUMP (every MCP call of every
test, Chinese UI and English UI), takes out what differs from run to run (timings, random
names, temporary paths, the order of concurrent calls) and compares the two word for word.
Uses the TEST_* variables like the tests (docs/development.md「检查与测试」).

2.0.0: the random tests (DBC_LEAK_SEED, DBC_VIEW_FUZZ_SEED, DBC_GUESS_FUZZ_SEED, DBC_WRITE_FUZZ_SEED)
get the same seeds in both languages, taken here and printed unless they are set already;
otherwise each language would make other statements. Besides timings and the tests' random names,
the rows of what the server keeps about all its sessions and databases (process lists, InnoDB
transactions, performance_schema and sys, pg_stat_activity, pg_db_role_setting, global status, table
status) aren't compared, nor how many there are: other sessions change them. Their columns, notes
and every other call are.

On a difference, both raw records of that run (the zh/ and en/ dumps) are copied to
src-tauri/target/agent-lang-diff/run1/ and the whole thing runs once more (a timing-dependent
difference doesn't repeat). Exit 1 only when the second run differs too (its records
in run2/ next to them). When only the first run differed, the last line says so and where its
records are.

`--against <commit>` (1.15.1) instead compares this tree with an earlier version, Chinese UI on
both sides: what agents get must stay word for word the same from version to version, except
for what RENAMED lists. The earlier tree comes from `git archive` and runs its own
tests/agent.rs; it is built in src-tauri/target/agent-against.
"""
import os, re, secrets, shutil, subprocess, sys, tempfile, pathlib

ROOT = pathlib.Path(__file__).resolve().parent.parent
RULES = [
    (re.compile(r'"elapsedMs":[0-9.]+'), '"elapsedMs":_'),
    (re.compile(r'\b\d+(\.\d+)? ?ms\b'), '_ms'),
    (re.compile(r'(agt|walk|n110|n114|v118_(?:stop|left|line|name|ping|maria)|rv\d?)([_:-])[0-9a-f]{6,}'), r'\1\2X'),
    (re.compile(r'\brv[0-9a-f]{8}\b'), 'rvX'),
    (re.compile(r'"rowsEstimate":\d+'), '"rowsEstimate":_'),
    # Random members / no fixed order.
    (re.compile(r'"command":"(SRANDMEMBER|SCAN|RANDOMKEY)","reply":.*?,"truncated"'), r'"command":"\1","reply":_,"truncated"'),
    # The search module's own timings and sizes; the ids Redis gives stream entries (the time).
    (re.compile(r'"command":"(FT\.INFO|FT\.PROFILE)","reply":.*?,"truncated"'), r'"command":"\1","reply":_,"truncated"'),
    (re.compile(r'"\d{13}-(\d+)"'), r'"_-\1"'),
    (re.compile(r'pg_terminate_backend\(\d+\)'), 'pg_terminate_backend(_)'),
    (re.compile(r'\[\["\d{3,}",'), '[["PID",'),
    (re.compile(r'actual time=[0-9.]+\.\.[0-9.]+'), 'actual time=_'),
    (re.compile(r'dbc-agt-[0-9a-f]+'), 'dbc-agt-X'),
    # The way to a server that a test cuts: a port of its own.
    (re.compile(r'\b(127\.0\.0\.1|localhost):\d{5}\b'), r'\1:_'),
    # The same written as Redis escapes (\x3a is the colon).
    (re.compile(r'(\\\\x3a)(?:\\\\x3\d){5}\b'), r'\1_'),
    # What the system says when the test cuts it: whichever it notices first.
    (re.compile(r'(?i)broken pipe( \(os error \d+\))?|connection reset by peer \(os error \d+\)'), '_lost'),
    (re.compile(r'"(at|createdAt|expiresAt|id)":\d+'), r'"\1":_'),
    # The time a document was written (MongoDB's $date), and the ObjectId the server gave it.
    (re.compile(r'\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(\.\d+)?(Z|[+-]\d{2}:\d{2})'), 'TIME'),
    (re.compile(r'"\$oid":"[0-9a-f]{24}"'), '"$oid":"OID"'),
    # The tests' random names end in suffix()'s 8 hex digits, right after a letter, _ or -
    # (v2wr_…, v2lk…, n5r_…, nosuch_…, vsame…, pl-one-…@m.example; some are written in capitals).
    (re.compile(r'(?i)(?<=[a-z_-])[0-9a-f]{8}(?![0-9a-f])'), 'X'),
    # MySQL's connection ids.
    (re.compile(r'(?i)\b(FOR CONNECTION|ps_thread_id\() ?\d+'), r'\1_'),
    # MySQL's process list: ids, ports, times and states of the server's other sessions.
    (re.compile(r'(?i)(processlist"\}.*?)"rows":\[\[.*?\]\](?=,")'), r'\1"rows":_'),
]

# Differences meant to be there since an earlier version: (old text, new text).
RENAMED = [("DB Client", "DBCubby")]

# What the server keeps about all its sessions and databases, read directly or through the tests'
# views over it (v_pl, vpl, vpl2, vcap_p…, 1pl, $pl over PROCESSLIST; v_trx, vtrx over INNODB_TRX;
# vmsg over performance_schema; v_act, v_fn, v_row over pg_stat_activity and pg_stat_get_activity;
# v_cfg over pg_db_role_setting). Other
# sessions come and go: how many rows there are and what is in them isn't compared.
SERVER_WIDE = re.compile(
    r'(?i)"(?:query|table)":"[^"]*?(?:processlist|innodb_trx|performance_schema\.|\bsys\.|pg_stat_activity|pg_stat_get_activity|pg_locks'
    r'|pg_db_role_setting|global_status|global status|table status'
    r'|\b(?:v_pl|vpl2?|vcap_p\d+|v_trx|vtrx|vmsg|v_act|v_fn|v_row|v_cfg|1pl)\b|\$pl\b)')
SERVER_ROWS = [
    (re.compile(r'"rows":\[.*\](?=,"rowCount")'), '"rows":_'),
    (re.compile(r'"rowCount":\d+'), '"rowCount":_'),
    (re.compile(r'\b\d+ 行'), '_ 行'),
]

KEYS = re.compile(r'"keys":\[(.*?)\]')

def sort_keys(m):
    # SCAN returns keys in no fixed order.
    items = re.findall(r'\{[^{}]*\}', m.group(1))
    return '"keys":[' + ','.join(sorted(items)) + ']'

# One page of several of a scan: where it stops, how many keys it has and how many pages there
# are is up to Redis. What the tool says about them is still compared.
PAGE = re.compile(r'^CALL scan_keys .*=> error=Some\(false\) \d+ 个 key')

def page(line):
    line = re.sub(r'("cursor":|cursor )(\\?")(?!0\\?")[^"\\]+', r'\1\2_', line)
    line = re.sub(r'\b\d+ 个 key', '_ 个 key', line)
    return KEYS.sub('"keys":_', line)

def norm(text):
    lines, pages = [], set()
    for line in text.splitlines():
        for rx, rep in RULES:
            line = rx.sub(rep, line)
        if SERVER_WIDE.search(line):
            for rx, rep in SERVER_ROWS:
                line = rx.sub(rep, line)
        if PAGE.match(line) and re.search(r'"cursor":"(?!0")', line):
            pages.add(page(line))
        else:
            lines.append(KEYS.sub(sort_keys, line))
    return sorted(lines) + sorted(pages)

KEEP = ROOT / "src-tauri" / "target" / "agent-lang-diff"
SEED_NAMES = ("DBC_LEAK_SEED", "DBC_VIEW_FUZZ_SEED", "DBC_GUESS_FUZZ_SEED", "DBC_WRITE_FUZZ_SEED")

def seeds():
    """The random tests' seeds, the same for both languages (and both runs): the ones set already,
    others taken here. Printed, so a run can be repeated."""
    out = {k: os.environ.get(k) or str(secrets.randbits(62)) for k in SEED_NAMES}
    print("seeds: " + " ".join(f"{k}={v}" for k, v in out.items()), flush=True)
    return out

def run_once(n, seed_env):
    """One run: the number of tests that differ (records kept in KEEP/run<n> when any)."""
    target = ROOT / "src-tauri" / "target"
    target.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=target) as d:
        env = dict(os.environ, DBC_AGENT_DUMP=d, **seed_env)
        # One test at a time: tests that run side by side see each other's schemas and
        # connections (list_schemas, processlist), which is not a language difference.
        r = subprocess.run(["cargo", "test", "--test", "agent", "--test", "agent_en", "--", "--test-threads=1"],
                           cwd=ROOT / "src-tauri", env=env)
        if r.returncode:
            sys.exit(r.returncode)
        zh, en = pathlib.Path(d, "zh"), pathlib.Path(d, "en")
        names = sorted({p.name for p in zh.glob("*.txt")} | {p.name for p in en.glob("*.txt")})
        bad = 0
        for name in names:
            a = norm((zh / name).read_text()) if (zh / name).exists() else []
            b = norm((en / name).read_text()) if (en / name).exists() else []
            if a != b:
                bad += 1
                print(f"== {name}: Chinese UI {len(a)} lines, English UI {len(b)} lines")
                for x in sorted(set(a) - set(b))[:10]:
                    print("  zh only:", x[:400])
                for x in sorted(set(b) - set(a))[:10]:
                    print("  en only:", x[:400])
        print(f"run {n}: {len(names)} tests compared, {bad} differ", flush=True)
        if bad:
            keep = KEEP / f"run{n}"
            shutil.rmtree(keep, ignore_errors=True)
            for side in (zh, en):
                if side.exists():
                    shutil.copytree(side, keep / side.name)
            print(f"run {n}: raw records kept in {keep}")
        return bad

def dump(root, tests, out, target=None, seed_env=None):
    env = dict(os.environ, DBC_AGENT_DUMP=str(out), **(seed_env or {}))
    if target:
        env["CARGO_TARGET_DIR"] = str(target)
    args = [a for t in tests for a in ("--test", t)]
    r = subprocess.run(["cargo", "test", *args, "--", "--test-threads=1"], cwd=root / "src-tauri", env=env)
    if r.returncode:
        sys.exit(r.returncode)

def against(ref):
    """The number of tests whose calls differ from `ref`'s once the new name is put in."""
    target = ROOT / "src-tauri" / "target"
    target.mkdir(exist_ok=True)
    with tempfile.TemporaryDirectory(dir=target) as d:
        d = pathlib.Path(d)
        old = d / "tree"
        old.mkdir()
        tar = subprocess.run(["git", "-C", str(ROOT), "archive", ref, "src-tauri", "examples"], check=True, stdout=subprocess.PIPE).stdout
        subprocess.run(["tar", "-x", "-C", str(old)], input=tar, check=True)
        (old / "dist").mkdir(exist_ok=True)
        (old / "dist" / "index.html").write_text("<html></html>")
        seed_env = seeds()
        dump(old, ["agent"], d / "old", target / "agent-against", seed_env)
        dump(ROOT, ["agent"], d / "new", seed_env=seed_env)
        a_dir, b_dir = d / "old" / "zh", d / "new" / "zh"
        names = sorted({p.name for p in a_dir.glob("*.txt")} | {p.name for p in b_dir.glob("*.txt")})
        bad = renamed = 0
        for name in names:
            a = (a_dir / name).read_text() if (a_dir / name).exists() else ""
            b = (b_dir / name).read_text() if (b_dir / name).exists() else ""
            for was, now in RENAMED:
                renamed += a.count(was)
                if was in b:
                    bad += 1
                    print(f"== {name}: still says {was!r}")
                a = a.replace(was, now)
            # Only what moves from run to run; the version of the app is one of those.
            version = re.compile(r'"version":"\d+\.\d+\.\d+"')
            a, b = (norm(version.sub('"version":_', t)) for t in (a, b))
            if a != b:
                bad += 1
                print(f"== {name}: {ref} {len(a)} lines, now {len(b)} lines")
                for x in sorted(set(a) - set(b))[:10]:
                    print("  before:", x[:400])
                for x in sorted(set(b) - set(a))[:10]:
                    print("  now   :", x[:400])
        print(f"against {ref}: {len(names)} tests compared, {renamed} times the name, {bad} other differences")
        return bad if names else 1

def main():
    if len(sys.argv) == 3 and sys.argv[1] == "--against":
        sys.exit(1 if against(sys.argv[2]) else 0)
    shutil.rmtree(KEEP, ignore_errors=True)
    seed_env = seeds()
    if run_once(1, seed_env) == 0:
        sys.exit(0)
    print("run 1 differs: running once more", flush=True)
    if run_once(2, seed_env):
        sys.exit(1)
    # Passed the second time: say so last, with where the first run's records are.
    print(f"ok on the second run; the first run differed, its records are in {KEEP / 'run1'}")
    sys.exit(0)

if __name__ == "__main__":
    main()
