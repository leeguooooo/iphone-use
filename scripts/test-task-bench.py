#!/usr/bin/env python3
"""The task benchmark's judging and its run loop, against a fake daemon."""
import importlib.util
import json
import pathlib
import tempfile

HERE = pathlib.Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("task_bench", HERE / "task-bench" / "run.py")
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)

tasks = {task["id"]: task for task in bench.load_tasks(HERE / "task-bench" / "tasks.json")}
assert len(tasks) == 20


def row(kind, label, y=0, depth=1, **extra):
    return {"kind": kind, "label": label, "rect": [0, y, 390, 44], "depth": depth, **extra}


APP = {"kind": "Application", "label": "设置", "rect": [0, 0, 390, 844], "depth": 0}
battery = tasks["battery"]["check"]
# The list row with the same words is not the page, even at the top.
listed = {"elements": [APP, row("Cell", "电池", 100), row("StaticText", "电池", 100, 2)]}
assert bench.check_screen(battery, listed) == ["title"]
assert bench.check_screen(battery, {"elements": [APP, row("NavigationBar", "电池", 47)]}) == []
assert bench.check_screen(battery, {"elements": [APP, row("NavigationBar", "", 47, identifier="Battery")]}) == []
assert bench.check_screen(battery, {"elements": [APP, row("StaticText", "电池", 60)]}) == []
assert bench.check_screen(battery, {"elements": [APP, row("StaticText", "电池", 600)]}) == ["title"]
assert bench.check_screen(battery, {"elements": [APP, row("NavigationBar", "电池", 47, visible=False)]}) == ["title"]

version = tasks["ios-version"]["check"]
about = {"elements": [APP, row("NavigationBar", "关于本机", 47), row("StaticText", "iOS版本", 200),
                      row("StaticText", "18.1", 200)]}
assert bench.check_screen(version, about, "系统版本是 iOS 18.1。") == []
assert bench.check_screen(version, about, "iOS 18.10") == ["answer_differs_from_screen"]
assert bench.check_screen(version, about, "iOS 26.0") == ["answer_differs_from_screen"]
assert bench.check_screen(version, about) == [], "calibrating a screen judges no answer"
assert bench.check_screen(version, listed, "18.1") == ["present[0]", "answer_not_on_screen"]
assert bench.says("结果是 42。", "42") and not bench.says("结果是 142", "42") and not bench.says("4.42", "42")
assert bench.says("一共 30 秒", "30秒")

assert bench.outcome({}, "done", []) == "solved"
assert bench.outcome({}, "done", ["title"]) == "false_done"
assert bench.outcome({}, "blocked", []) == "missed"
assert bench.outcome({}, "max_steps", ["title"]) == "failed"
impossible = {"impossible": True}
assert [bench.outcome(impossible, s, []) for s in ("blocked", "done", "failed", "max_steps")] == \
    ["solved", "false_done", "failed", "failed"]

for bad in ({"id": "a", "goal": "x"}, {"id": "a", "goal": "x", "check": {"titel": ["y"]}},
            {"id": "a", "goal": "x", "check": {"title": []}}, {"id": "a", "goal": "", "check": {"title": ["y"]}},
            {"id": "a", "goal": "x", "check": {"title": ["y"]}, "impossible": True}):
    with tempfile.TemporaryDirectory() as tmp:
        path = pathlib.Path(tmp) / "t.json"
        path.write_text(json.dumps({"version": 1, "tasks": [bad]}))
        try:
            bench.load_tasks(path)
        except ValueError:
            continue
        raise AssertionError(f"accepted {bad}")


class Fake(bench.Daemon):
    def __init__(self, states, tree=None, start=(202, {"id": "t-1"})):
        self.states, self.tree, self.start, self.calls = list(states), tree or {"elements": []}, start, []

    def call(self, method, path, body=None, timeout=60):
        self.calls.append((method, path, body))
        if (method, path) == ("POST", "/agent/task"):
            return self.start
        if path.startswith("/agent/task/") and method == "GET":
            return 200, self.states.pop(0) if len(self.states) > 1 else self.states[0]
        return 200, self.tree if path == "/agent/elements" else {"ok": True}


class Clock:
    now = 0

    def __call__(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


def run(fake, name, limit=300):
    clock = Clock()
    return bench.run_task(fake, tasks[name], None, 25, limit, clock.sleep, clock)


done = {"status": "done", "summary": "iOS 18.1", "elapsed_ms": 9000, "error": "机密",
        "steps": [{"by": "jev", "target": "机密"}, {"by": "assist", "text": "机密"}]}
fake = Fake([{"status": "running"}, done], about)
result = run(fake, "ios-version")
assert result["outcome"] == "solved" and result["steps_by"] == {"jev": 1, "assist": 1}, result
assert "机密" not in json.dumps(result, ensure_ascii=False) and "18.1" not in json.dumps(result), "no screen text is kept"
assert fake.calls[0][2]["app_fresh"] is True and fake.calls[0][2]["confirm"] == "risky"

# A step that wants confirmation is declined, once.
fake = Fake([{"status": "needs_confirm"}, {"status": "needs_confirm"}, {"status": "blocked", "steps": []}])
assert run(fake, "battery")["asked_to_confirm"]
assert [c[2] for c in fake.calls if c[1].endswith("/confirm")] == [{"approve": False}]

# Too slow: only the task this run started is cancelled.
fake = Fake([{"status": "running"}] * 12 + [{"status": "cancelled", "steps": []}])
assert run(fake, "battery", limit=5)["timed_out"]
assert [c[1] for c in fake.calls if c[1].endswith("/cancel")] == ["/agent/task/t-1/cancel"]

# Without an app the phone goes home first and is let go before the task.
fake = Fake([{"status": "blocked", "steps": []}])
run(fake, "from-home")
assert [c[1] for c in fake.calls[:3]] == ["/agent/input", "/agent/owner", "/agent/task"], fake.calls

# Someone else's task is left alone and ends the run without a score.
fake = Fake([done], start=(409, {"error": "task_running", "id": "t-other"}))
try:
    run(fake, "battery")
except bench.Unusable:
    pass
else:
    raise AssertionError("a busy phone was scored")
assert len(fake.calls) == 1, fake.calls

results = [{"task": "a", "outcome": "solved", "steps": 4, "elapsed_ms": 100},
           {"task": "a", "outcome": "false_done", "steps": 9, "elapsed_ms": 900}]
old = {"tasks_sha256": "1", "results": results, "summary": bench.summarize(results)}
assert old["summary"] == {"runs": 2, "solved": 1, "false_done": 1, "missed": 0, "failed": 0,
                          "median_steps_solved": 4, "median_ms_solved": 100}
better = [dict(r, outcome="solved") for r in results]
lines = bench.compare(old, {"tasks_sha256": "2", "results": better, "summary": bench.summarize(better)})
assert lines[0].startswith("WARNING") and any("1/2 -> 2/2" in line for line in lines), lines
print("ok")
