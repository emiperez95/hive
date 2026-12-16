# Task boards (`hive task`, `/tasks/<project>`)

Code: `common/tasks.rs` (backend, notes parser), `common/task_schema.rs` (fields and checks), `cli/task.rs`,
`serve/tasks.html`. Fields and their values: [task-schemas.md](task-schemas.md).

Not the conversation board (that is in [web.md](web.md)). A **task** is an Apple Reminder in the project's
list; its notes start with a `key: value` header, then `---`, then free text. A conversation may work on one
(`conversation:`) or on none.

```toml
[projects.thesis.tasks]
list = "Thesis"                     # the Reminders list
columns = ["review"]                # extras only: the five core columns are always there
group_by = "epic"                   # lanes (optional)
filter = { project = "symposium" }  # one list shared by several projects
strict = true                       # enforce the schema on writes (default: off)
```

The default board is the project of the current directory, worktrees included.

## Writes

Reminders is the user's own data, edited from their phone too, and **keeps no history**.

- **Every write to a task re-reads it through `get_owned`**, which refuses one outside the project's list
  or filter. That keeps phone edits, and keeps the LAN-reachable endpoints away from other reminders.
- `Notes` changes only the header lines it was asked to: other keys, their order and the body survive
  (on a strict board, fields are put in canonical order).
- **Append to a body; rewrite it only when asked.** `--body` prints the old text to stderr, and that is
  the only copy left.
- A body edit never touches the header, and always writes the `---`: without it a body line like
  `Summary: …` would be read as a field.
- An edit that changes nothing writes nothing. Reminders' `modified` date is the staleness clock, and any
  write resets it.
- A title edit may not lose or change its `[PREFIX-nnn]` id, which notes and PRs cite.
- Nothing migrates reminders implicitly.

## Columns

`todo doing blocked tracking done`, the same on every board. `tracking` = watching only, nothing owed.
`done` completes the reminder, and moving out re-opens it. A configured `columns` can't drop a core one.

`filter` both selects and stamps: a task added here gets the filter's fields, or it would vanish from the
board it was added to.

## Schema

- `strict` checks **what is written**, not the whole task, so an old untidy task can still be moved.
  `hive task lint` reports the rest, including edits made in the Reminders app.
- `blocked` and `blocked-by` go together; `done` and completed go together. No placeholders (`none`, `-`):
  leave the field out.
- `renames` are applied together, so two fields can swap. Remove the table once the reminders are
  migrated, or it misreads the new field.
- A one-off field is `x-<name>`. Any other undeclared field is refused on a strict board.
- `title`, `due` and `priority` are Reminders' own fields and never go in the header.

## The page

- `web_fields` guards the `fields` of an add: strict boards only, plain names, one short line (a newline
  would start another field), never `status` or a `filter` field. The schema then checks the names.
- Reads are cached for 4 s, and the cache is dropped on every write. Only the latest 15 completed tasks
  are loaded; the CLI can't address older ones.

## Backend

It runs the apple-reminders skill's CLI (`~/.claude/skills/apple-reminders/bin/reminders`, or
`HIVE_REMINDERS_CMD`), which is not shipped with hive. Calls are capped at 30 s, because the first one can
sit on a macOS permission prompt. It must return `modified` and `completedAt`.

`hive --filter` is a global flag, so a subcommand can't use `-f`: clap panics when that subcommand runs.
