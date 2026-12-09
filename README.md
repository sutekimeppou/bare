# Bare

Bare is a coding agent with a fast, fullscreen terminal UI. The model runs
Python to do its work and can edit its own context.

## Install

```sh
cargo install --locked --git https://github.com/sutekimeppou/bare
```

## Login

```sh
bare login
```

Type `/` to find commands and skills. Use `/model` to switch models and
`/resume` to reopen a saved chat.

Bare downloads Python on first use. The tool supports arm64 and x86-64 on macOS
and glibc-based Linux. The `bash()` helper requires Bash. Tool code runs with your
local permissions, without a sandbox.

## Config

Bare works without a config file. To set defaults for a model, create
`~/.bare/config.json` (or `$BARE_HOME/config.json`):

```json
{
  "model_settings": {
    "openai/gpt-6.2-sol": {
      "reasoning_effort": "medium",
      "service_tier": "priority",
      "prompt_file": "prompts/sol.md"
    }
  }
}
```

Relative `prompt_file` paths are resolved from `~/.bare` (or `$BARE_HOME`),
so this example reads `~/.bare/prompts/sol.md` by default.

If a model has no `prompt_file` set, Bare uses the global prompt at
`~/.bare/PROMPT.md` (or `$BARE_HOME/PROMPT.md`). If that file does not exist,
Bare uses its built-in prompt.

Run `bare models` to find the IDs available to your account. Add the `openai/`
prefix in config; omit it when running `bare --model ID`.

## License

MIT. See [LICENSE](LICENSE).
