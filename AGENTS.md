# Balance bot

Rust service that checks a Postgres database about once a minute and reports changes to Telegram. It watches blocks forged, delegator arrivals and departures, and live stake for the Perch Labs stake pool.

The container runs on `10.10.88.3` as `balance-bot-service-1`. SSH as `gilbertnm` with the key already on this Mac. Compose service name is `service`.

## Secrets

Copy local credentials into `.env`. The process reads database and Telegram settings from the environment.

- Do not commit `.env`, `config.yaml`, `config.yaml.old`, tokens, or `.cursor/handoff.md`.
- Do not put passwords or tokens in source, comments, or the hand-off file.
- Required environment variables: `HOST_ADDRESS`, `PORT`, `USER`, `PASSWORD`, `DB_NAME`, `TELEGRAM_CHAT_ID`, `TELEGRAM_THREAD_ID`, `TELEGRAM_TOKEN`.
- Matrix login stays on unless `MATRIX_SYNC=0`. The Tokio console stays off unless `TOKIO_CONSOLE=1`.

## Runtime

Keep the poll loop alive. A failed query, an empty address lookup, or a Telegram timeout is logged and retried on the next minute. Do not use `expect` or `unwrap` on those paths.

Use one Postgres connection and reconnect when it closes. Build the image in release mode. `compose.yaml` restarts the container unless it was stopped on purpose.

A code change does not reach the host until the image is rebuilt and the container is recreated. Build from a local checkout with `DOCKER_HOST=ssh://gilbertnm@10.10.88.3` and `COMPOSE_PROJECT_NAME=balance-bot`. The server does not keep a copy of this source tree. A rebuild does not need an image prune first. After the new container is confirmed healthy, docker image prune, run with the same DOCKER_HOST, removes all dangling images on that host, including the previous bot image. Skip it while a rollback might be needed.

Matrix sync stops when `matrix.forum.balanceanalytics.io` presents a certificate whose hostname does not match. The poll loop keeps running. Set `MATRIX_SYNC=0` to skip that login.

## Working mode

`main` is the released service. Do not commit on it. Land work in this order, and do not stop between steps once the user has asked for that step:

1. Branch from current `main`. Name it `cursor/` plus the enhancement, in a few words that say what the change does (`cursor/keep-poll-loop-running`). Do not use a date, initials, or a name that only says who made the branch.
2. Commit only the intended files. Never commit `.env`, tokens, or `.cursor/handoff.md`.
3. Push the branch.
4. Open a pull request into `main`. Use `.github/PULL_REQUEST_TEMPLATE.md` as the body and fill every section from the diff. Do not stop to ask what the description should say.
5. When the user asks to process or merge the pull request, mark a draft ready and merge it. Do not ask for a second confirmation.
6. Check out local `main` and pull so it matches GitHub. Do this in the same turn as the merge.

Do not push or merge unless that step was asked for. A request to process the pull request and merge includes steps 5 and 6.

## Session continuity

Run `/abra-handoff` to end a session and `/abra-resume` to start one. The hand-off writes `.cursor/handoff.md` (gitignored). A shared `sessionStart` hook on this Mac adds that file to every new chat. The hook fires only when a chat is created, not when one is resumed or summarized, so run `/abra-resume` when returning to an older chat. Lasting knowledge goes in this file. Short-lived state goes in the hand-off file. Never put secret values in the hand-off.
