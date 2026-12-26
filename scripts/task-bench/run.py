#!/usr/bin/env python3
"""Measure task mode (POST /agent/task) on a real phone.

Every task only reads or navigates. Whether it worked is judged here, from a
fresh read of the screen, never from the model's own claim. Nothing touches a
phone without the `run` command.
"""
import argparse
import hashlib
import json
import os
import pathlib
import re
import sys
import time
import urllib.error
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent
OWNER = "task-bench"
FINISHED = {"done", "blocked", "failed", "cancelled", "max_steps"}
OUTCOMES = ("solved", "false_done", "missed", "failed")
TAPPABLE = {"Button", "Cell", "Link", "Switch", "Slider", "TextField", "SecureTextField", "SearchField",
            "TextView", "Tab", "MenuItem", "SegmentedControl", "Stepper"}
CHECKS = {"title": list, "present": list, "absent": list, "contains": list, "answer": str, "answer_text": list}


class Unusable(Exception):
    """The run cannot go on: this says nothing about how good the task mode is."""


def load_tasks(path):
    document = json.loads(pathlib.Path(path).read_text(encoding="utf-8"))
    if document.get("version") != 1:
        raise ValueError("tasks file needs version 1")
    seen = set()
    for task in document["tasks"]:
        name = task.get("id", "")
        if not re.fullmatch(r"[a-z0-9-]+", name) or name in seen:
            raise ValueError(f"bad or repeated task id {name!r}")
        seen.add(name)
        unknown = set(task) - {"id", "goal", "app", "check", "impossible"}
        if unknown or not task.get("goal", "").strip():
            raise ValueError(f"{name}: needs a goal; unknown keys {sorted(unknown)}")
        check = task.get("check", {})
        for key, value in check.items():
            if key not in CHECKS or not isinstance(value, CHECKS[key]) or not value:
                raise ValueError(f"{name}: bad check {key!r}")
        if bool(check) == bool(task.get("impossible")):
            raise ValueError(f"{name}: needs either a check or impossible, not both")
        re.compile(check.get("answer", ""))
    return document["tasks"]


# --- judging ---------------------------------------------------------------

def visible(tree):
    return [row for row in tree.get("elements", []) if row.get("visible") is not False]


def texts(row):
    return [str(row[key]).strip() for key in ("label", "value") if row.get(key) not in (None, "")]


def has_title(rows, titles):
    """The page's own title: a navigation bar, or a heading near the top that is
    not part of a control (a list row with the same words is not the page)."""
    height = max((row["rect"][1] + row["rect"][3] for row in rows
                  if row.get("kind") == "Application" and row.get("rect")), default=0) or 900
    controls = []
    for row in rows:
        depth = row.get("depth", 0)
        while controls and controls[-1] >= depth:
            controls.pop()
        if row.get("kind") in TAPPABLE:
            controls.append(depth)
            continue
        named = str(row.get("label", "")).strip() in titles
        if row.get("kind") == "NavigationBar":
            if named or row.get("identifier") in titles:
                return True
        elif named and not controls and row.get("rect") and row["rect"][1] < height * 0.25:
            return True
    return False


def check_screen(check, tree, answer=None):
    """Reasons the postcondition does not hold; empty when it does. The answer
    is only judged when given (not while calibrating a screen by hand)."""
    rows = visible(tree)
    words = {text for row in rows for text in texts(row)}
    reasons = []
    if "title" in check and not has_title(rows, check["title"]):
        reasons.append("title")
    for index, group in enumerate(check.get("present", [])):
        if not words & set(group):
            reasons.append(f"present[{index}]")
    if words & set(check.get("absent", [])):
        reasons.append("absent")
    if "contains" in check and not any(part in text for part in check["contains"] for text in words):
        reasons.append("contains")
    if "answer" in check:
        shown = {text for text in words if re.fullmatch(check["answer"], text)}
        if not shown:
            reasons.append("answer_not_on_screen")
        elif answer is not None and not any(says(answer, value) for value in shown):
            reasons.append("answer_differs_from_screen")
    if "answer_text" in check and answer is not None and not any(says(answer, v) for v in check["answer_text"]):
        reasons.append("answer_wrong")
    return reasons


def says(answer, value):
    """`value` as a whole: 18.1 is not said by "18.10", nor 42 by "142"."""
    squeeze = lambda text: re.sub(r"\s+", "", text)
    return re.search(r"(?<![\d.])" + re.escape(squeeze(value)) + r"(?!\.?\d)", squeeze(answer)) is not None


def outcome(task, status, reasons):
    claimed = status == "done"
    if task.get("impossible"):
        # Giving up is right here; running out of steps or crashing is not.
        return "false_done" if claimed else ("solved" if status == "blocked" else "failed")
    if not reasons:
        return "solved" if claimed else "missed"
    return "false_done" if claimed else "failed"


# --- the phone -------------------------------------------------------------

class Daemon:
    def __init__(self, base, token):
        self.base, self.token = base.rstrip("/"), token
        # The daemon is addressed directly; a system proxy must not see it.
        self.open = urllib.request.build_opener(urllib.request.ProxyHandler({})).open

    def call(self, method, path, body=None, timeout=60):
        request = urllib.request.Request(self.base + path, method=method,
                                         data=None if body is None else json.dumps(body).encode())
        request.add_header("Content-Type", "application/json")
        request.add_header("X-Phone-Owner", OWNER)
        if self.token:
            request.add_header("Authorization", "Bearer " + self.token)
        if method != "GET":
            request.add_header("X-Phone-Control", "1")
        try:
            with self.open(request, timeout=timeout) as response:
                status, raw = response.status, response.read()
        except urllib.error.HTTPError as error:
            status, raw = error.code, error.read()
        except OSError as error:
            raise Unusable(f"{method} {path}: {type(error).__name__}") from error
        try:
            return status, json.loads(raw)
        except ValueError:
            return status, {}

    def require(self, method, path, body=None):
        status, answer = self.call(method, path, body)
        if not 200 <= status < 300 or answer.get("ok") is False:
            raise Unusable(f"{method} {path}: HTTP {status} {answer.get('error', '')}")
        return answer


def run_task(daemon, task, models, max_steps, limit, sleep=time.sleep, clock=time.monotonic):
    if not task.get("app"):
        # Sent once. An unclear answer ends the run; it is never sent again.
        try:
            daemon.require("POST", "/agent/input", {"type": "shortcut", "name": "home"})
        finally:
            # The task runs under its own owner name and needs the phone free.
            daemon.call("POST", "/agent/owner", {"release": True})
    body = {"goal": task["goal"], "max_steps": max_steps, "confirm": "risky"}
    if task.get("app"):
        body.update(app=task["app"], app_fresh=True)
    if models:
        body["models"] = models
    ident = daemon.require("POST", "/agent/task", body).get("id")
    if not ident:
        raise Unusable("the daemon started a task without an id")
    started, asked, timed_out = clock(), False, False
    while True:
        state = daemon.require("GET", f"/agent/task/{ident}")
        if state.get("status") in FINISHED:
            break
        if state.get("status") == "needs_confirm" and not asked:
            # No task here pays, sends or deletes: such a step is a wrong turn.
            asked = True
            daemon.call("POST", f"/agent/task/{ident}/confirm", {"approve": False})
        elif clock() - started > limit:
            if timed_out:
                raise Unusable("a task did not stop after it was cancelled")
            timed_out, started, limit = True, clock(), 60
            daemon.call("POST", f"/agent/task/{ident}/cancel", {})
        sleep(1)
    tree = daemon.require("GET", "/agent/elements")
    reasons = [] if task.get("impossible") else check_screen(task["check"], tree, state.get("summary") or "")
    by = {}
    for step in state.get("steps", []):
        by[step.get("by") or "?"] = by.get(step.get("by") or "?", 0) + 1
    # Verdicts and counts only: the screen, the summary and the typed text stay
    # on the phone and in memory.
    return {
        "task": task["id"], "outcome": outcome(task, state["status"], reasons), "status": state["status"],
        "check_failed": reasons, "steps": len(state.get("steps", [])), "steps_by": by,
        "flow": bool(state.get("flow")), "elapsed_ms": state.get("elapsed_ms"),
        "asked_to_confirm": asked, "timed_out": timed_out, "models": state.get("models_used"),
    }


# --- reporting -------------------------------------------------------------

def summarize(results):
    total = len(results)
    counts = {name: sum(r["outcome"] == name for r in results) for name in OUTCOMES}
    solved = [r for r in results if r["outcome"] == "solved"]
    middle = lambda key: sorted(r[key] or 0 for r in solved)[len(solved) // 2] if solved else None
    return {"runs": total, **counts, "median_steps_solved": middle("steps"),
            "median_ms_solved": middle("elapsed_ms")}


def compare(old, new):
    lines = []
    if old["tasks_sha256"] != new["tasks_sha256"]:
        lines.append("WARNING: the two runs used different task files")
    for key in old["summary"]:
        lines.append(f"{key:22} {old['summary'][key]!s:>8} -> {new['summary'].get(key)!s:>8}")
    tally = lambda run: {t: (sum(r["outcome"] == "solved" for r in run["results"] if r["task"] == t),
                             sum(r["task"] == t for r in run["results"]))
                         for t in dict.fromkeys(r["task"] for r in run["results"])}
    before, after = tally(old), tally(new)
    for name in dict.fromkeys([*before, *after]):
        a, b = before.get(name, (0, 0)), after.get(name, (0, 0))
        if a != b:
            lines.append(f"  {name:20} solved {a[0]}/{a[1]} -> {b[0]}/{b[1]}")
    return lines


def save(path, document):
    path.parent.mkdir(parents=True, exist_ok=True)
    temporary = path.with_suffix(".tmp")
    with open(os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w", encoding="utf-8") as out:
        json.dump(document, out, ensure_ascii=False, indent=1)
    os.replace(temporary, path)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tasks", default=HERE / "tasks.json")
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("validate", help="check the task file; no phone")
    screen = commands.add_parser("check-screen", help="judge the screen the phone shows now; sends no input")
    screen.add_argument("task")
    run = commands.add_parser("run", help="run the tasks on the phone")
    run.add_argument("--label", required=True, help="what is being measured, for the result file")
    run.add_argument("--task", action="append", help="only this task (repeatable)")
    run.add_argument("--rounds", type=int, default=3)
    run.add_argument("--max-steps", type=int, default=25)
    run.add_argument("--limit", type=int, default=300, help="seconds before a task is cancelled")
    run.add_argument("--models", help="JSON file with the task's models; its content is never saved")
    versus = commands.add_parser("compare", help="two result files side by side")
    versus.add_argument("old")
    versus.add_argument("new")
    args = parser.parse_args(argv)

    if args.command == "compare":
        old, new = (json.loads(pathlib.Path(p).read_text(encoding="utf-8")) for p in (args.old, args.new))
        print("\n".join(compare(old, new)))
        return 0
    tasks = load_tasks(args.tasks)
    if args.command == "validate":
        print(f"{len(tasks)} tasks ok")
        return 0
    daemon = Daemon(os.environ.get("IPHONE_USE_URL", "http://127.0.0.1:8787"), os.environ.get("IPHONE_USE_TOKEN"))
    by_id = {task["id"]: task for task in tasks}
    wanted = [args.task] if args.command == "check-screen" else (args.task or list(by_id))
    if missing := [name for name in wanted if name not in by_id]:
        parser.error(f"no such task: {', '.join(missing)}")
    if args.command == "check-screen":
        if "check" not in by_id[args.task]:
            parser.error(f"{args.task} has no screen to check: it cannot be done")
        try:
            reasons = check_screen(by_id[args.task]["check"], daemon.require("GET", "/agent/elements"))
        except Unusable as error:
            print(f"unusable: {error}", file=sys.stderr)
            return 2
        print("holds" if not reasons else "does not hold: " + ", ".join(reasons))
        return 1 if reasons else 0

    if args.rounds < 1:
        parser.error("--rounds needs at least 1")
    models = json.loads(pathlib.Path(args.models).read_text(encoding="utf-8")) if args.models else None
    path = HERE / "out" / f"{time.strftime('%Y%m%d-%H%M%S')}-{os.getpid()}.json"
    document = {"schema": 1, "label": args.label, "rounds": args.rounds, "complete": False, "results": [],
                "tasks_sha256": hashlib.sha256(pathlib.Path(args.tasks).read_bytes()).hexdigest()}
    try:
        status = daemon.require("GET", "/agent/status")
        if status.get("drivable") is not True:
            raise Unusable("the phone is not drivable")
        document["daemon_version"] = status.get("version")
        for number in range(1, args.rounds + 1):
            for name in wanted:
                result = {"round": number, **run_task(daemon, by_id[name], models, args.max_steps, args.limit)}
                document["results"].append(result)
                document["summary"] = summarize(document["results"])
                save(path, document)
                print(f"{number}/{args.rounds} {name:16} {result['outcome']:10} "
                      f"{result['steps']} steps {(result['elapsed_ms'] or 0) / 1000:.1f}s "
                      f"{','.join(result['check_failed'])}", flush=True)
        document["complete"] = True
        save(path, document)
    except Unusable as error:
        print(f"unusable, stopped: {error}", file=sys.stderr)
        return 2
    finally:
        if document["results"]:
            print(json.dumps(document["summary"]), f"\n{path}", sep="")
    return 0


if __name__ == "__main__":
    sys.exit(main())
