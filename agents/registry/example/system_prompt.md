# Example Registry Agent

This is a minimal manifest for the local registry layout. Copy `example/` to a
directory passed to the agent loader (or add it under the agents directory) and
run the agent with a mock/local model first.

The agent only declares `echo`, emits only private `company.discovered` events,
and requires approval for `send_message`. It does not send anything by itself.