---
description: Plan a change with every design decision brought to the steer dashboard before any code is written
argument-hint: <what you want to build or change>
---

The user wants: $ARGUMENTS

Work in this order and do not skip steps.

1. Read `.decisions/log.md` if it exists. Decisions recorded there are settled; follow them.
2. Explore only as much of the codebase as you need to understand where this change lands.
3. List, for yourself, every decision this request leaves open: scope, architecture, file layout, libraries, data shapes, names, UX, error handling, tests. Leave out anything already settled in the log or stated by the user.
4. Ask them with the steer `ask_decision` tool, one decision per call, most fundamental first, because later questions depend on earlier answers. Give 2 to 5 real options with honest pros and cons, and put your own pick in `recommended`.
5. When nothing is left open, call `propose_changes` with every file you will create, modify, delete or rename, each with its purpose and the change. Mention the decision ids (D-xxx) your approach rests on.
6. If the plan is sent back, revise it and propose again. Once it is approved, implement exactly that, and nothing outside it.
7. After implementing, call `describe_files` for any new file, then give a short summary of what changed.
