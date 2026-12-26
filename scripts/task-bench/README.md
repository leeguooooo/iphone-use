# Task mode benchmark

Measures `POST /agent/task` ([docs/agent-task.md](../../docs/agent-task.md)): how many of 20 tasks
get done, in how many steps and how fast. Run it before and after changing the task engine, its
prompts or its models. [agent-bench](../agent-bench/README.md) measures the other path, a Claude
session calling the MCP tools.

It drives a real iPhone and spends model tokens, so CI only runs its offline tests
(`scripts/test-task-bench.py`).

```bash
scripts/task-bench/run.py validate                                # no phone
scripts/task-bench/run.py check-screen battery                    # judge the screen shown now; no input
scripts/task-bench/run.py run --label main --rounds 3             # all tasks, three times
scripts/task-bench/run.py run --label main --task battery --rounds 1
scripts/task-bench/run.py compare out/before.json out/after.json
```

`IPHONE_USE_URL` and `IPHONE_USE_TOKEN` select the daemon. `--models FILE` sends the `models` object
of a task; without it the daemon uses its own. The file is read, never copied into the results.

## What counts as done

After each task the script reads the screen itself and checks the page, and for a question, that the
answer names the value on that screen. The model's own "done" is never proof.

| Outcome | Task said done | Screen agrees |
|---|---|---|
| `solved` | yes | yes |
| `false_done` | yes | no |
| `missed` | no | yes |
| `failed` | no | no |

Two tasks cannot be done (the page or value does not exist): there `blocked` is `solved` and `done`
is `false_done`. A phone that is not ready, or busy with someone else's task, stops the run with
exit 2 and is not scored.

Three rounds of 20 tasks show large changes only. One task flipping once is noise.

## Before the first run on a phone

The checks list the Chinese and English page names. They were written without a phone and differ
between iOS versions, so open each page by hand once and run `check-screen` on it. A task whose check
does not hold on the right page needs its names corrected in `tasks.json` first.

## Safety

Tasks only read or navigate, and a step that asks for confirmation is declined. A model can still
tap the wrong switch in Settings: use a phone where that does not matter, and watch the first round.
The models see the screens they pass through, such as the names of nearby Wi-Fi networks.

Results go to `out/` (git-ignored, mode 0600) and hold verdicts, step counts, times and model
names, no screen text, answers or typed text.
