## Bare’s design goals

Keep the harness minimal so the model can choose how to work and the user can easily follow and steer it.

- Give the model primitives it can compose in Python. If a workflow fits in a short script, leave it there. Add a helper when it unlocks a capability the model otherwise lacks.
- Limit fixed runtime instructions and tool descriptions to capabilities, mechanics, and constraints. Keep behavioral guidance where users can override it.
- Let the model manage its own context. It decides what to inspect, retain, summarize, or discard. Keep intermediate data out of the conversation unless the model asks to see it.
- Keep optional integrations invisible until configured: no prompt text, tool entries, or setup reminders. Use only the models and credentials the user explicitly selects.

## Terminal UI

Keep Bare compact and understandable at a glance.

- Prefer plain text. Avoid decorative glyphs like `·` and `›`. Their generic, templated look clashes with Bare’s visual style. Reserve symbols for structure, like the rails connecting nested calls.
- Reuse the closest existing interaction and layout where possible. A new picker should feel like autocomplete. Borrow behavior from other agents, not their visual style.
- Omit labels that repeat what’s already visible.
- When proposing a layout change, show a compact before/after in monospace, including the states that change.

## Change policy

- Do not update documentation unless user explicitly asks to do so.
- Do not add automated tests unless user explicitly asks to do so.
