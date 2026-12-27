<div align="center">

<img src="assets/icon.png" width="128" alt="Two overlapping Safari tabs">

# safari-shared-mcp

**Give each agent a tab in one shared Safari automation session.**

[![Homebrew](https://img.shields.io/badge/brew-aayush9029%2Ftap%2Fsafari--shared--mcp-black?logo=homebrew)](https://github.com/Aayush9029/homebrew-tap)
[![Sponsor](https://img.shields.io/badge/Sponsor-❤-db61a2?logo=github)](https://github.com/sponsors/Aayush9029)

<img src="assets/demo.gif" alt="Checking the local service and available commands" width="800">

</div>

## Install

On macOS with Safari 27 or later, [enable remote automation and external agents in Safari](https://developer.apple.com/documentation/safari-developer-tools/connecting-an-ai-agent-to-safari). Then run these commands once per macOS user.

```sh
brew install aayush9029/tap/safari-shared-mcp
safari-shared-mcp install
safari-shared-mcp status
```

## Connect your agents

Remove any direct `safaridriver --mcp` registration and add this stdio server to each client. If a GUI client cannot find Homebrew, use the absolute path from `command -v safari-shared-mcp`. Restart the client to load its new tools.

```json
{
  "mcpServers": {
    "safari-shared": { "command": "safari-shared-mcp" }
  }
}
```

**Only connect agents you trust with the same accounts.** Tabs share cookies and site storage within the automation session. Clients can list and select each other’s tabs. Use separate macOS users when you need account isolation.

## How it works

1. The first client starts a per-user service through launchd. Clients communicate over a private Unix socket. The service runs Apple's built-in Safari MCP driver.
2. The first page action opens a tab for that client. The service selects the right tab before each page action. To resume a specific tab, use `list_tabs` and `switch_tab`.
3. Close the tabs you open. The service closes a tab that nobody used for an hour.
4. After 30 minutes without calls and without open tabs, the session ends. With tabs open, it ends after six hours without calls. The service then deletes the cookies, sign-ins and site data that Safari stored for the session. Safari itself keeps them on disk. If all clients leave earlier, a small helper process stays until this is done.

## Keep a sign-in for another day

Most work needs no profile. A task that needs the same sign-in on a later day, such as a daily check, can keep it in a named profile. The server adds one tool, `profiles`, to Safari's own.

| Arguments | Effect |
| --- | --- |
| `{"action": "list"}` | Show each name, reason, size, creation day and last use. |
| `{"action": "create", "name": "…", "reason": "…"}` | Create an empty profile and open it in a new session. |
| `{"action": "open", "name": "…"}` | Open it again with its saved sign-ins. |
| `{"action": "close"}` | Save it and end its session. |
| `{"action": "delete", "name": "…"}` | Delete it with its sign-ins. |

- Opening a profile ends the current session. It waits up to 45 seconds for other clients to close their tabs. While a profile is open, calls of other clients wait in the same way and then fail. The profile closes after ten minutes without calls.
- macOS delays a new Safari session when the previous one started less than ten seconds ago.
- Safari does not store session cookies on disk, so a site that uses only those asks for the sign-in again.
- Profiles are in `~/Library/Application Support/safari-shared/profiles`, readable only by you. They hold live sign-ins, and backups include them.
- macOS keeps background services out of Safari's data. The stdio clients therefore do this file work with the access of the app that runs them. Allow that app under **Full Disk Access** in System Settings. Without it, `status` counts the sessions that wait for cleanup, and profiles stay closed.

## Differences from Safari's own server

- When a page is still empty after `navigate_to_url`, the service reads it again for up to about three seconds.
- When Safari cannot write a screenshot to `savePath`, the service takes it again without that path and returns the path that Safari chose.
- Safari's descriptions mention `$uid(N)` in scripts, which Safari 27 does not support. The service leaves that out.

## Manage the service

| Command | Effect |
| --- | --- |
| `safari-shared-mcp status` | Check the service without starting it or printing page details. |
| `safari-shared-mcp status --tabs` | List the tabs with any titles and URLs Safari supplies. Keep this output private. |
| `safari-shared-mcp install --replace` | Restart with the current binary after an upgrade or migration. |
| `safari-shared-mcp uninstall` | Stop the service and remove its LaunchAgent. |

Wait for active clients to finish before replacing or uninstalling the service. Both end the automation session and its sign-ins. When a page does not answer, only its own tab is blocked. Reads give up after 30 seconds and other calls after 150. If an action times out, check the page before you repeat it.

[Build, test and benchmark](PERFORMANCE.md) · [MIT license](LICENSE)
