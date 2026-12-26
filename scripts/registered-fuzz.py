#!/usr/bin/env python3
"""1.15.1: 「更新」 in Settings › AI agent must never change anything but the one path.

Puts thousands of valid Codex (TOML) and Cursor (JSON) configuration files together at random
from pieces people write, lets `agent/registered.rs` list and update them (the test
`cases_from_disk`), and compares the result with Python's own readers. Exit 1 when anything
else changed, when something that isn't our registration is offered 「更新」, or when one of
ours isn't shown at all.

    python3 scripts/registered-fuzz.py [seed]
"""
import collections, copy, json, os, pathlib, random, subprocess, sys, tempfile, tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent
OLD = "/Applications/DB Client.app/Contents/MacOS/db-client"
NEW = OLD.replace("DB Client", "DBCubby")
R = random.Random(int(sys.argv[1]) if len(sys.argv) > 1 else 1151)
FAKE = f'[mcp_servers.fake]\ncommand = "{OLD}"\nargs = ["--mcp"]\n'

# Three quotes where they open nothing, and multi-line strings with a registration in them.
LURES = [
    "model = \"x\" # don't use \"\"\" here", "# '''", "y = 1 # say \"\"\" or '''",
    "sep = '\"\"\"'", "sep2 = \"'''\"", 'esc = "a\\"\\"\\"b"', "many = ['\"\"\"', \"'''\"]",
    f'p1 = """\n{FAKE}"""', f"p2 = '''\n{FAKE}'''", f'p3 = """\na \\""" b\n{FAKE}"""',
    f'p4 = """a""" # """\np5 = """\n{FAKE}"""', f"p6 = \"\"\"'''\n{FAKE}\"\"\"", 'one = """x"""',
]
PLAIN = ['model = "gpt"', "# plain comment", f"# command = \"{OLD}\"", f'was = 1 # "{OLD}"',
         'arr = [\n  ["a", "b"],\n  ["c"],\n]', f'notify = ["{OLD}", "--x"]', f'note = "run {OLD} --mcp"']
ARGS = ['args = ["--mcp"]'] * 8 + ["args=[ '--mcp', ] # x", 'args = [\n  "--mcp",\n]', 'args = ["--mcp", "-v"]', "args = []", ""]

def toml_case():
    top = R.sample(PLAIN, R.randint(0, 3)) + (R.sample(LURES, R.randint(1, 2)) if R.random() < .5 else [])
    R.shuffle(top)
    tables = []
    for n in R.sample(["dbclient", "other", '"my db"', "'q.x'", "a-b", "x_1"], R.randint(1, 4)):
        q = R.choice([f'"{OLD}"', f"'{OLD}'"])
        body = [R.choice([f"command = {q}", f"command={q} # c", f"  command\t= {q}", f'"command" = {q}', 'command = "npx"', f'command = """{OLD}"""' if R.random() < .2 else f"command = {q}"]), R.choice(ARGS)]
        body += R.sample(["startup_timeout_sec = 20", 'env = { K = "sk" }', "enabled = true", f'desc = "{OLD}"'], R.randint(0, 2))
        if R.random() < .1:
            body.append(f'desc2 = """\ncommand = "{OLD}"\n"""')
        R.shuffle(body)
        tables.append(R.choice(["[mcp_servers.%s]"] * 4 + ["[ mcp_servers . %s ] # t", '["mcp_servers".%s]']) % n + "\n" + "\n".join(body) + "\n")
        if R.random() < .2:
            tables.append(f'[mcp_servers.{n}.env]\ncommand = "{OLD}"\nargs = ["--mcp"]\n')
    tables.insert(R.randint(0, len(tables)), R.choice(["", f'[[mcp]]\ncommand = "{OLD}"\nargs = ["--mcp"]\n', '[profiles.p]\nmodel="x"\n']))
    s = "\n".join(top) + "\n" + "\n".join(tables)
    return s.replace("\n", "\r\n") if R.random() < .3 else s

def json_case():
    servers = {}
    for n in R.sample(["dbclient", "my db", "é", 'a"b', "x"], R.randint(1, 4)):
        servers[n] = R.choice([
            {"command": OLD, "args": ["--mcp"]}, {"command": OLD, "args": ["--mcp"], "env": {"K": OLD}},
            {"command": OLD}, {"command": OLD, "args": [OLD]}, {"command": "npx", "args": ["--mcp"]},
            {"command": "/bin/sh", "args": ["-c", f"'{OLD}' --mcp"]}])
    v = {"a": OLD, "n": 1.5, "mcpServers": servers, "z": [OLD, {"command": OLD, "args": ["--mcp"]}]}
    if R.random() < .5:
        v = dict(reversed(v.items()))
    t = json.dumps(v, indent=R.choice([None, 2, "\t"]), ensure_ascii=R.random() < .5)
    return t.replace("/", "\\/") if R.random() < .3 else t

def one_path_replaced(text, after):
    """`after` is `text` with exactly one quoted old path turned into the new one, byte for byte."""
    new = json.dumps(NEW)
    for old in (json.dumps(OLD), f"'{OLD}'", json.dumps(OLD).replace("/", "\\/")):
        at = text.find(old)
        while at >= 0:
            if text[:at] + new + text[at + len(old):] == after:
                return True
            at = text.find(old, at + 1)
    return False

def main():
    stats = collections.Counter()
    bad = 0
    with tempfile.TemporaryDirectory() as d:
        d = pathlib.Path(d)
        n = 0
        while n < 8000:
            s = toml_case()
            try:
                tomllib.loads(s)
            except tomllib.TOMLDecodeError:
                continue
            (d / f"{n}.toml").write_bytes(s.encode())
            n += 1
        for i in range(2000):
            (d / f"j{i}.json").write_bytes(json_case().encode())
        r = subprocess.run(["cargo", "test", "--lib", "-q", "--", "agent::registered::cases::cases_from_disk"],
                           cwd=ROOT / "src-tauri", env=dict(os.environ, DBC_REGISTERED_CASES=str(d)), stdout=subprocess.DEVNULL)
        if r.returncode:
            sys.exit(r.returncode)
        for f in sorted(d.iterdir()):
            if f.suffix == ".out":
                continue
            toml = f.suffix == ".toml"
            load, key = (tomllib.loads, "mcp_servers") if toml else (json.loads, "mcpServers")
            text = f.read_bytes().decode()
            v = load(text)
            rows = json.loads((d / (f.stem + ".out")).read_text())
            servers = v.get(key, {})
            ours = {n for n, s in servers.items() if s.get("command") == OLD and s.get("args") == ["--mcp"]}
            def wrong(what):
                nonlocal bad
                bad += 1
                if bad <= 5:
                    print(f"-- WRONG: {what}: {f.name}\n{text[:1200]}")
            for o in rows:
                if not o["simple"]:
                    stats["by hand" if o["server"] else "mentioned"] += 1
                    continue
                if o["server"] not in ours:
                    wrong(f"update offered for {o['server']!r}")
                    continue
                if o["next"] is None:
                    stats["refused when pressed"] += 1
                    continue
                want = copy.deepcopy(v)
                want[key][o["server"]]["command"] = NEW
                try:
                    same = load(o["next"]) == want
                except ValueError:
                    same = False
                stats["updated"] += 1
                if not same:
                    wrong("another value changed")
                if not one_path_replaced(text, o["next"]):
                    wrong("more than the one path changed in the text")
                if toml and ('"""' in text or "'''" in text):
                    wrong("a file with three quotes was updated")
            if not rows and any(OLD in json.dumps(s, ensure_ascii=False) for s in servers.values()):
                wrong("nothing shown")
    print(dict(stats), f"wrong: {bad}")
    sys.exit(1 if bad or not stats["updated"] else 0)

if __name__ == "__main__":
    main()
