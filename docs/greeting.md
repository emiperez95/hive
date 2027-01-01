# The daily greeting

Code: `cli/greeting.rs` (opening, closing the earlier ones, the command, the passes), `common/greeting.rs` (when one is due, the
record), `config::GreetingConfig`.

hive opens a conversation once a day in a project, and names it `Greeting 2027-01-02`. **That is all it knows**: what the
conversation does is a text in the project.

```toml
[greeting]                          # ~/.hive/config.toml; nothing opens without it
project = "secretary"               # a registered project
prompt_file = "docs/greeting.md"    # in that project
after = "05:00"                     # default; the local clock
model = "sonnet"                    # default
effort = "medium"                   # default: low, medium, high, xhigh or max
```

`[[greeting]]` instead, once for each, when there are several: one a project, each under its project's auth profile. A value or
a setting that is not understood turns that one off. `hive greeting --dry-run` and `cache/greeting.log` name it, and the
others go on. The file is read before each look, so a change needs no restart of `hive web`.

| Command | |
|---|---|
| `hive greeting [project]` | go to today's, or open it now (also before the hour, and after failed tries) |
| `hive greeting --no-switch` | the same, and no screen moves; one whose window was closed stays closed |
| `hive greeting --dry-run` | when the next one is due, and why there is none yet |

## When

- `hive web` looks once a minute, and nothing opens while none runs. **An older `hive web` that still runs opens none**: `--dry-run`
  asks the running one and says so.
- From `after` on, when none was opened that day. Hours late is fine: the Mac slept, or was off. **Nothing is made up** for a
  missed day. Before `after` it is still yesterday, so nothing opens then, whatever yesterday was like.
- The day and the hour are those of the clock on the wall, so a clock change opens no second one and skips none. One that is on
  record for tomorrow counts too (a flight west); one from further ahead was a wrong clock, and does not.
- One that was opened by hand at 04:00 is that day's.
- **After a reboot it waits until some conversation is open again** (`held_after_reboot`): with nothing open, `open-windows.json` is the
  list of what to reopen, and a Claude started on its own would replace it. Closing every conversation by hand looks the same. By
  hand it opens all the same, like `hive new`, and that list is then gone.

## Once

`cache/greetings.json` holds the last 60 tries of each project: day, conversation id, time, and the outcome.

- **The try is written before the start**, under `greetings.lock`, which is held until the outcome is written. A hive that can't
  take the lock starts nothing (other state files are written without theirs after 2 s; here that could open two).
- A try without an outcome belongs to a hive that ended in the middle. The next look settles it: opened when its Claude runs or is
  starting (its argv), or it has a transcript, else failed.
- **Opened means that Claude's own record names the conversation**, or that its process stayed for 20 s.
- **A start that fails** is tried again after 5 and after 15 minutes, then not any more that day. Its window is closed, and the
  end of what it said is the reason. After the third one there is a notification.
- What keeps a start from being tried (no such file, a file outside the project, a folder Claude was never told to trust) costs no
  try: it opens in the minute after that is put right. There is a notification for it too.
- A notification comes once a day for each reason, and not when the project is muted. A wrong value in `config.toml` is only in the
  log and in `--dry-run`.
- A `greetings.json` that can't be read opens nothing, and is left as it is.

## The conversation

- An ordinary one: in the project's own checkout and session, in a window that no client is moved to, with permission mode `auto`. It
  has no manager and no mode. The project's startup command is used as for `hive ask` ([children.md](children.md#starting-a-conversation)), so a
  `--model` in there wins.
- **The title is `claude --name`** (measured with 2.1.358): Claude writes it as `custom-title` in the first line of the transcript and again at
  every turn, makes up no title of its own, and keeps it after an answer and a `--resume`. hive puts `custom-title` first everywhere.
- The prompt is one line from hive (the date, and where the text is from) and then the file, at most 100 KB. It is read by hive and
  handed over from a file like any long prompt; nothing in it is run by a shell.
- When its turn ends and nobody looks at it, it pings like any other.

## The ones before

When one opens, the windows of the earlier ones are closed; their transcripts stay. An idle one is put to sleep first, which ends its
Claude by the rules of `hive sleep`, and then its window goes. It stays open, with the reason in the log, when it

- is awake, and was used within `[sleep] after_minutes` (60 unless set) or has a warm prompt cache;
- is on a screen, or was in the last 10 minutes, asleep or not. Those 10 minutes are in the memory of `hive web`: by hand, with none
  that answers, only what is on a screen right now counts;
- is pinned, or its window was split: what runs beside it would be closed too;
- has a draft, work in the background, a wakeup or a cron, or anything else that keeps one awake ([conversations.md](conversations.md#asleep));
- waits for another conversation, started one that is still out, or has a message on its way.

It is looked at again when the next one opens.
