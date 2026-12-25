# Working on bash-harness

**Do not design for backward compatibility unless the user explicitly asks for it.** Choose the simplest design for the current requirements, even if it breaks existing sessions, configuration, or scripts.

- When changing a format or interface, replace the old one. Don't add or retain legacy readers, migrations, aliases, or fallback paths solely to support older versions.
- Update affected callers, tests, and documentation to use the new design. For example, the session reader only needs to support records the current harness writes.
- Keep current behavior reliable: recovering an interrupted write from the current version is not backward compatibility.

Read the relevant sections of [DESIGN.md](DESIGN.md) before changing harness behavior. It describes the current design, not a requirement to preserve it.
