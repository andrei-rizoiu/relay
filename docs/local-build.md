# Local build settings

Copy `relay-local.example.json` to the ignored `relay-local.json` at the
repository root before building. Set the absolute MCP source and filter
paths, allowed MCP server names, and allowed spawn environment keys there.
The source MCP definitions must use the configured filter over stdio with
`--allow <tools> -- <command> ...`; read-only tool validation still applies.

Cargo validates and embeds these settings at build time. The build watches
both files, including creation or removal of the local file. Without a local
file it uses the neutral example. The example paths are placeholders: filtered
MCP spawns require a build with real paths. No local settings file is read at
runtime; the MCP source itself is still read when spawning a selected server.
Unit tests always use the example settings and temporary MCP fixtures.

Keep local settings and binaries built with them private: embedded settings
can be recovered from build artifacts. The example contains no credentials.
