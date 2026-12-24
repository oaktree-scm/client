# Agents

An agent works with its own key, in your name, and only with the access you give it. Everything it
does is recorded under its own name next to yours.

```sh
oak agent coder --into ../coder --path src
oak commit -m "with help" --helper ../coder
```

- The agent runs with `OAK_HOME` set to the folder that was made for it. Keep that folder outside the
  repository, and never share it: whoever has it can act as the agent.
- `--path` limits what it may change. `--allow` gives exactly the permissions you name; without it an
  agent can do what the `write` role can, if you can do that too.
- It works for as long as your own session at most. For automation that has to keep running, make an
  account of the organization instead, which stays until someone removes it:

```sh
oak agent deploy --into ../deploy --path charts --lasting
oak service-account remove svc.acme.deploy --org acme
```

- An agent's approval of a review doesn't count, unless the organization decides that it does.
- `oak mcp` serves every command to an agent over standard input and output.
- `oak token list` shows the agents that work in your name and `oak token revoke` ends one at once.
  Lasting accounts are in `oak member list`.
