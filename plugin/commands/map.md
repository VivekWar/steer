---
description: Have Claude draft a one-line purpose for every undescribed file, shown in the steer dashboard
argument-hint: [folder to limit to]
---

Build the file map for this project so the user can see what every file is for.

1. Read `.decisions/filemap.json` if it exists. Leave entries with `"by": "you"` alone.
2. List the project's files (respect .gitignore; skip generated, vendored and lock files). If the user gave a folder, only map that: $ARGUMENTS
3. For each file without a purpose, read enough of it to say what role it plays: what it is responsible for and who uses it. One plain line, no filler words like "This file".
4. Save them with the steer `describe_files` tool, in batches of about 40.
5. Finish with a short overview of how the project is organised: the main folders and what lives in each.

This is description only. Do not change any files.
