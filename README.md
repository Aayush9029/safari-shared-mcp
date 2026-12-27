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
3. Close the tabs you open. The service checks for abandoned tabs every five minutes and retires them after an hour without a client. It leaves the last tab open to preserve the session.

## Manage the service

| Command | Effect |
| --- | --- |
| `safari-shared-mcp status` | Check the service without starting it or printing page details. |
| `safari-shared-mcp status --tabs` | Include handles and any titles and URLs Safari supplies. Keep this output private. |
| `safari-shared-mcp install --replace` | Restart with the current binary after an upgrade or migration. |
| `safari-shared-mcp uninstall` | Stop the service and remove its LaunchAgent. |

Wait for active clients to finish before replacing or uninstalling the service. Both end the automation session and its sign-ins. If an action times out, check the page before you repeat it.

[Build, test and benchmark](PERFORMANCE.md) · [MIT license](LICENSE)
