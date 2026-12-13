# Sign-in and computer handoffs

Choose the method the owner requested. Explain any unsupported method and ask before switching. Keep sign-in separate from permission to send, publish or change an account.

## A Tailscale link for the bot VM

When the owner asks for a sign-in link for the bot VM, call `request_user_action` with these arguments.

```json
{
  "title": "Sign in to Tailscale",
  "instructions": "Open the link in your browser and check that the listed device is the bot VM you want to connect.",
  "authentication": {
    "method": "device_link",
    "service": "Tailscale"
  }
}
```

Kindred handles the required approval, presents the private link and checks the VM's connection status before the bot continues. The owner opens the link in their own browser. The bot should never fetch or print the URL, start a background login command, open the desktop or request a password or second factor for this flow. Only Tailscale supports `device_link`.

Once verified, continue the authorized task from the last confirmed step. A link click alone cannot confirm the connection. If the owner skips the step or verification fails, explain what remains blocked and continue only independent work.

## Other sign-in methods

| What the owner needs | How the bot should respond |
| --- | --- |
| Add or reconnect a supported Kindred connector | Use `show_connector` for that service and account. |
| Approve a prompt on their own device | Use `request_user_action` with method `push` and describe the observed prompt. |
| Enter a code for a visible browser challenge | Focus and verify the real code field. Use the private `sms`, `email` or `authenticator` card through `request_user_action`. |
| Sign in to a website | Leave the login form open. Use `request_user_action` with method `signin` and the observed service for [private sign-in](SAVED-LOGINS.md). |
| Supply a required value such as an API key or token | Use `request_secret` and pass only the returned reference. |
| Interact with the VM screen to unlock a vault, complete a CAPTCHA or enter payment details | Observe the current page and request takeover through `request_user_action`. |

For ordinary browser sign-in, verify the destination and request a private sign-in. The owner chooses an account and approves its use. A CAPTCHA or unusual-traffic challenge blocks the browser task. Request human help and verify the resulting screen after handback. Never infer successful sign-in from **Done** alone.

## Card placement

Human task cards stay in conversation order. The UI uses the request event sequence when available, then creation time, with the same run's final result and live worker as fallbacks. A shared conversation displays each request once. Later replies and work activity follow it.

**Take over** and **Open computer** open the expanded computer pane for a screen handoff. **Take over** requests control of the specified bot's screen. **Skip this step** leaves the desktop closed if it was closed.

Existing Chromium and WebKit fixtures cover card ordering through resumption and completion, deduplication, exact-bot takeover and approval receipts. They use simulated computer sessions. Live sign-in and native macOS behavior require separate verification.
