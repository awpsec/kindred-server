# Computer handoff workflow

A bot can pause on the website it needs. The handoff card names the bot,
shows the current step and offers appropriate actions. For website passwords
use **Sign in** to approve a [saved login](SAVED-LOGINS.md) or enter one
privately. For screen-only steps, use **Take over**, finish the step, close
any password-manager windows, and choose **Done & resume**. **Skip this step**
does not open a computer pane.

The runtime checks for a successful observation after the last computer
action before accepting a handoff. A request without an earlier computer
action is permitted. The guide directs the bot to inspect the page first.
The task records the instructions and a done or skipped outcome.

In the UI, **Take over** enables the screen takeover and opens a controlled
session. While takeover is active, the bot's screen lease is released and the
bot remains suspended. The **Done with subtask** control is visible only while
the selected screen reports takeover. Completion closes interactive controls,
waits for the screen lock, records the outcome, and returns the screen to bot
control. Repeated matching completion requests are idempotent.

After the handback, a fresh successful screenshot is required before the bot
can rely on the resulting page. A screenshot with no image or a failed
screenshot does not satisfy this requirement. A skipped handoff is incomplete
and does not prove that login, verification, or account access succeeded.

Cancellation expires the pending human task and prevents a late completion
from resuming the run. Restart expiry follows the same fail-closed rule. A
resume is bound to the task's run and bot identity, so a stale or cross-bot
task cannot resume another run.

The computer action gate is enforced in runtime dispatch for computer input,
`guest_exec`, and `local_exec` while a resumed handoff still lacks its fresh
observation. `handoff_needs_observation` is run-scoped and compares the latest
`user_action_done` with the latest successful screenshot; screenshots from
another run do not satisfy it.

The saved-login dialog and the one-time secure entry card are separate.
The dialog can submit a login only on a matching pending website request.
No password, code or vault passphrase belongs in the instructions, chat,
events or shared screenshots. The sign-in fixtures use synthetic data.

Relevant implementation and tests:

- `src/user_tasks.rs`: task lifecycle, lease release, resume binding, and
  observation predicates.
- `src/runtime.rs`: human-task tool and post-handoff action dispatch.
- `src/screen_control.rs`: takeover state and control identity.
- `src/web.rs`: authenticated completion route and screen-lock serialization.
- `tools/frontend/test-user-flows.cjs`: actual `app.js` fixture coverage for
  takeover, controlled session, duplicate Done clicks, and returned control.
- `src/user_tasks.rs` test module: synthetic cancellation, restart expiry,
  screenshot failure, repeated handoff, and cross-run/bot resume coverage.
