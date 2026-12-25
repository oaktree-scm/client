# Rules for landing

The default branch only changes by landing. An administrator of the repository decides what landing
needs. Rules you don't name stay as they are.

```sh
oak repo set-policy --approvals-needed 1 --required-checks check
oak repo set-policy --checks-before-landing --merge-queue
oak repo set-policy --protected-branches main,release/* --resolve-comments-first
oak repo get
```

- `--required-checks` names pipelines. They have to pass before landing with
  `--checks-before-landing`, and otherwise run right after it.
- `--fenced-paths` are never merged automatically and need a person's approval.
- Nobody's approval counts for changes they wrote part of, or that their own agent made. Someone else
  has to approve, so a team of two can't land a branch both worked on while an approval is needed.
  `oak review get` says for each approval whether it counts.
- Changes with a private key, an access token or a token of this server are refused. `--example-secrets`
  names the paths where made-up keys are fine, such as test data.
- `none` empties a list: `--required-checks none`.
- With a rule that needs approval, `oak land` is refused: use `oak propose`, and land the review.

```sh
oak propose --reviewer ben
oak review get 1
oak review diff 1
oak review land 1
```

Who may do what comes from roles: `read`, `triage`, `write`, `maintainer` and `owner`.

```sh
oak collaborator set ben --role write
oak member set ben --role member
```
