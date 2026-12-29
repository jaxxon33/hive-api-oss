# Picking an agent by quota

hive-api saves all quota readings every ten minutes and works out what is
usual. No model is involved. These three read-only endpoints are on the same
host as `/api/usage` and have the same access rule. They return quota numbers,
agent names and public keys, never credentials or the feed's address.

## Before you hand over work: `/api/history/recommend`

```sh
curl -s https://hive.example.invalid/api/history/recommend
```

1. Go down `agents` from `rank` 1.
2. Skip an agent whose `fit` has no entry for your kind of work. `1` is its best
   work, `3` a last resort. The ranking is about quota only and does not know the job.
3. Take the first one left whose `status` is `ok` or `free`.

| `status` | Meaning |
| --- | --- |
| `ok` | Has quota. |
| `free` | A local model. Nobody checked that it is running. |
| `near-limit` | Over 90% of its 5-hour window. Small jobs only, or wait for the reset. |
| `unknown` | No usable reading. Look at `/api/usage` before relying on it. |
| `blocked` | Out of quota until `resetsAt`: a short window at 95% or more, or a long one at 100%. Do not pick it. |

`usableHeadroom` is the percent of the weekly or monthly quota that would go
unused at the reset, after the burn usual for each hour from now until then.
Agents are in this order: 5% or more to spare (most first), free local models,
little to spare or a very small pool, `near-limit`, `unknown`, `blocked`.

- **Agents with the same `pool` share one quota.** Two jobs for two of them
  spend it twice as fast.
- **A percentage is not an amount.** 10% of a large plan can be more work than
  50% of a small one. `smallPool` marks the worst case.
- **`hoursUntilReset` matters.** 60% to spare with 5 hours left can rarely all
  be used, because the 5-hour window caps it.
- `projectionBasis: "pace"` means less than a day of history, so the number is a
  rough guess from this window alone. `stale` means the last refresh failed.
- An empty `fit` normally puts an agent in `notRanked`. To show its quota in
  the ranking for information, set `"rank_quota": true` on that roster entry.
  Its `fit` stays empty. Skip it when assigning work.

Dispatch, if you run it, ranks by how soon spare quota expires and by fit, so
its first choice can differ. Both use the same rule for `blocked`.

## What is usual: `/api/history/summary`

`?tz=Europe/Paris` sets the time zone of the hourly figures (default UTC). Each
provider has one entry per quota window:

| Field | Meaning |
| --- | --- |
| `usedPercent`, `resetsAt`, `hoursUntilReset` | Now. `null` when the window has not started or the reading is too old. |
| `projectedHeadroomAtReset` | Percent likely to go unused at the reset. |
| `burnPerHour` | Average percent used per hour, idle hours included. |
| `burnPerHourByHour` | The same for each hour of the day, from midnight. `null` until there is an hour of data. |
| `typicalUsedAtReset` | Median percent used when the window reset. |
| `timesFull`, `resetsSeen`, `fullShare` | How many finished windows reached 100%, out of how many. |
| `hoursWatched` | Hours of history behind the averages. |

Weekly figures need a few weeks before `typicalUsedAtReset` means much: check
`resetsSeen`. A window that is always full at the reset is a pool to spare; one
that resets half used has room for more work.

## Raw readings: `/api/history`

`?provider=<id>` picks one provider, and `?since=<ISO 8601>` starts after that
time (default: 24 hours ago). At most 2,000 snapshots come back, oldest first.
When `nextSince` is set, ask again with it as `since`. A `stale` or `error`
provider has no metrics in that snapshot, so a failed refresh never looks like
an idle hour.
