# Contracts

pb-runner has two external contracts: one with the passivbot engine it embeds,
one with the pbtb-rust control plane that launches it. Both are versioned
here; changes require a DECISIONS entry.

## 1. Engine pin

| Engine line | passivbot tag | commit | local checkout | fork branch for rlib build (pinned commit) |
|---|---|---|---|---|
| 9 | `v9.0.0` | `ce9c2e4e1d1cd9089f55fbd10f9badf78a50f782` | `E:\projects\pb-v900` | `iengai/passivbot` `pb-runner/rlib-v9.0.0` @ `5003500` (D27) |
| 8 | `v8.1.0` | `7af64f3e930f4cf0cbb5fb88f31e9ce9594b0eb9` | `E:\projects\passivbot` | `iengai/passivbot` `pb-runner/rlib-v8.1.0` @ `e808cfd` (P1.1) |
| 7 | `v7.12.0` | `fc6b9e016e04a3723bb5fe8847f1500049fa982c` | `E:\projects\pb-v712` | `iengai/passivbot` `pb-runner/rlib-v7.12.0` (P1.1, after line 8) |

- The runner calls exactly the same entry point the Python bot calls:
  `passivbot_rust::orchestrator::compute_ideal_orders(&OrchestratorInput)`
  (Python wrapper: `compute_ideal_orders_json`, `passivbot-rust/src/python.rs`).
  On line 9 it first runs `orchestrator_input::validate`, the wrapper's own
  input checks (D27).
- The runner's version string embeds the engine tag: `0.x.y+pb8.1.0`.
- Any engine bump goes through the "Upgrade procedure" in PLAN.md.

## 2. Container contract with pbtb-rust

Reference: `E:\projects\pbtb-rust\deploy\passivbot-image\{Dockerfile.ecs,entrypoint.sh}`.

| Item | Python image today | pb-runner image |
|---|---|---|
| Env in | `BUCKET`, `USER_ID`, `BOT_ID` | same |
| Startup | entrypoint downloads `s3://$BUCKET/$USER_ID/$BOT_ID/$BOT_ID.json` -> `/app/configs/$BOT_ID.json` and `.../api-keys.json` -> `/app/api-keys.json` (uses aws cli in image) | same files, same paths. Download done by the Rust binary itself (aws-sdk-s3) so the image needs no aws cli or shell; env names unchanged |
| Exec | `python src/main.py configs/$BOT_ID.json` | `pb-runner --live` (config path optional when the env is set: the binary uses the downloaded `configs/$BOT_ID.json`). Without `--live` the container only plans and logs (dry run), which is the shadow-run mode for P5.2. |
| `api-keys.json` shape | `{ "<live.user>": {"exchange":"bybit","key":"…","secret":"…"}, "referrals": {…} }` | same; runner reads the entry named by `live.user` |
| Exit codes | 10 missing env, 20/21 download failed, 22 empty file | keep identical |
| Logs | stdout/stderr -> CloudWatch `/ecs/scalable-cluster-dev/passivbot[-v8]` | stdout JSON lines (tracing), same log-group convention with a `-rs` suffix (P6) |
| Memory reservation | 400 MB per task | to be measured; target <= 64 MB |
| Task-def family | `scalable-cluster-dev-passivbot` (7), `…-passivbot-v8` (8) | new families per line, selection per D7 |
| Egress | NAT instance fixed EIP (Bybit keys are IP-whitelisted) | unchanged |
| Write-back | none known (pbtb-rust observes ECS task state via EventBridge; balances via Bybit API from its own Lambda) | none (verified 2026-09-08, PLAN P6.4: the Python entrypoint only downloads; pbtb-rust reads ECS events and the exchange, never the container's files). |
| Restarts | the Python process restarts the bot in-process after a 60 s cooldown when its hourly error budget trips (`restart_bot_on_too_many_errors`, 10/h) and leaves its loop (exit 0) once restarts in 24 h exceed `live.max_n_restarts_per_day` (passivbot.py:22690-22740) | same in-process loop (`main.rs` `run_live`/`run_bot`: budget trip or failed warmup -> teardown, 60 s cooldown, fresh bot; exit **30** once `live.max_n_restarts_per_day` is exceeded). What ECS/pbtb-rust provides: the task-state-change lambda (`usecase/reconcile_stopped_task.rs`) re-launches a stopped task **only** when the stop is memory-related (`exit_code == 137` and stop code not `UserInitiated`); any other exit, including 30, leaves the bot stopped until the user starts it again, exactly as with the Python image. The restart counter is therefore per process and is not persisted across container restarts (D19 item 3). |

## 3. Config contract

- Input config is the unmodified passivbot live config JSON (v8.x for the
  line-8 binary, v7.x for line 7). The `pbtb` top-level block (telebot
  metadata) and `strategy_name` are ignored, as the Python bot ignores them.
- `live.user` selects the key in `api-keys.json`; `live.approved_coins`,
  `live.ignored_coins`, `coin_overrides`, forager settings and bot params are
  consumed exactly as in the Python bot (docs/PORT_INVENTORY.md lists the
  reading code).
- A config with `live.fake_scenario_path` set means "fake exchange" (P5
  mock), never a real connection.
