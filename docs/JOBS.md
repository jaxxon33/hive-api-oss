# Scheduled agent jobs

`GET /api/jobs` returns `{configured,collectedAt,jobs}`. Each row has `id`,
`name`, `host`, `schedule`, nullable `enabled`, `result` (`ok`, `failed`,
`running`, `never`, `unknown`), nullable `lastRunAt`/`nextRunAt`, `controllable`
and nullable `error`. Status reads require a paired device or owner. Failures
are never converted to green or zero. The server shares one 30-second cache,
with six SSH probes at a time, a 20-second per-host deadline and a 25-second
collection deadline. No history is
stored by hive-api. The Apple TV is view-only because it holds no owner key.

`POST /api/jobs/{id}/enabled` takes exactly `{enabled: boolean}` and requires
owner NIP-98 or an owner session with CSRF. View/triage device and proposal
tokens are refused even if general sign-in is optional. The server clears its
cache before a control attempt and requires a read-back; timeouts are unknown
outcomes, never success. Refresh before deciding to retry. Only external
inventory IDs resolve to scheduler targets; nothing in HTTP can supply a host,
unit, path or command. SSH uses BatchMode and strict existing host-key checks.

Set `HIVE_JOBS_FILE` to an absolute path outside the repository. The inventory
is loaded and validated at startup; invalid configuration fails startup.
Use [the example inventory](../deploy/jobs.example.json) as a template. Register
only jobs that the service account should be able to observe or control.
Remote jobs need a configured SSH alias and a pinned host key. A local
systemd entry uses the API host's user manager without SSH.

For a launchd job, configure the pause bridge using `deploy/launchd-job.py` and
provide its state directory in the inventory. Camera jobs require a compatible
file bridge in the configured directory. Verify status and controls with a
disposable timer before enabling them for real jobs.

## Routines (scheduled agent messages)

`GET /api/routines` returns `{routines:[...]}`: the owner's scheduled Buzz
workflows (kind 30620, `trigger.on: schedule`) signed by the owner or an owner
alias, newest first, at most 200. Same read auth as `/api/jobs`. Each row has
`id`, `name`, `ownerPubkey`, `channelId`/`channelName`, `text` (the message the
first step posts), `cron` or `interval` (UTC), `description`, `enabled`,
`editable` (one plain `send_message` step, the only shape Hive creates),
`revision` (current definition event id, for `expected-revision`), nullable
`nextRunAt`, `updatedAt`, nullable `agentPubkey` and nullable `lastRun`
`{status, result, startedAt, error, messageId, replies, agentReplied,
agentPubkey}`. Hive
records the chosen agent as `agent=<hex>` in the description; `result` is `ok`
once the agent that run was sent to has replied in its thread. Hive names the
routine's step `ask_<first 60 hex of the agent>`, and the relay copies the
executed step id into each run's trace, so the target comes from the
definition that actually ran: editing the agent later keeps past results and
people named in the task don't count. `lastRun.agentPubkey` is that agent when
its full key is known. Runs without such a step id give `unknown`.
Workflows without `agent=` accept any reply. Otherwise `result` is `waiting` for the first 30
minutes without one, then `noReply`; `failed` and `running` follow the relay
run status.

hive-api never creates or changes routines. The apps publish owner-signed
events straight to the relay: a kind 30620 definition (new `d` = workflow id,
`h` = channel), an update with `expected-revision` (pause = `enabled: false`)
and a kind 5 deletion with `a` = `30620:<owner>:<id>`. Each run posts a normal
top-level message in the project, so `@Agent` in the text wakes that agent and
the reply is an ordinary Hive thread.

`nextRunAt` is computed only for `M H * * *` and `M H * * MON,WED` crons and
for intervals after a first run. Use day names: the relay's cron parser counts
numeric days from 1 = Sunday, so `1-5` means Sunday to Thursday.

Self-hosted servers must grant `hive_reader` SELECT on `workflows` and
`workflow_runs` (hive-server `scripts/db-reader.sh`).
