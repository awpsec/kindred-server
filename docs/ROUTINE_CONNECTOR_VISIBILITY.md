# Routine connector visibility

A Slack or Gmail event can wake a bot without starting a conversation in Kindred. Its automatic calls stay in task history. Delivering a Slack reply leaves the conversation in Slack, including when a provider returns a summary afterward. A quiet check leaves an archived conversation closed.

When the bot needs a decision, Kindred shows the approval, question or request in the bot’s chat. Inbox alerts, monitor failures and requested Slack alerts still reach the owner. If one batch needs both a Slack reply and a separate alert in Kindred, the monitor marks the report with `notify_owner`. The same permissions apply to every action.

A request typed in Kindred keeps its usual inline connector cards and result, even when the bot uses Slack or Gmail. Scheduled checks also keep their usual connector cards. A scheduled Gmail review through Claude is separate from a Gmail event monitor.

The server identifies monitor work from the original event and carries that identity across automatic continuations. The run list and details include `monitor_origin` for these tasks. On upgrade, Kindred hides earlier automatic receipts and successful Slack delivery summaries when the corresponding delivery record exists. It keeps the underlying records, including decisions, for review.
