# True when the Bash command is a git invocation that bypasses the git hooks:
#   git ... --no-verify   or   git commit -n (incl. clustered short flags like -nm)
#   or   git ... -c core.hooksPath=... (redirects hooks away entirely, case-insensitive
#   since git config keys are; `=` is required since that's git's own -c syntax).
# Intervening git options are tolerated in all three patterns, so `git --no-pager
# commit -n` / `git -c core.hooksPath=/dev/null commit -n` are still caught, and
# `commit` must be its own token (not a substring like `--grep=commit`) to avoid
# a false positive there.
# Quoted spans are stripped first, but only when they stand alone as a whole
# argument (bounded by whitespace/start/end) — so a flag mentioned only inside a
# commit message (e.g. -m "note -n here") is not counted. A quoted span GLUED to
# a value-taking short flag (-m/-c/-C/-F, e.g. -m"free text") is then stripped
# whole too — its content is the flag's value, not further flags, so prose
# inside it (e.g. mentioning --no-verify) is never scanned. Any quote characters
# still remaining after that are dropped outright, so an actually
# quote-concatenated flag (e.g. -"n", --no-"verify") is reconstructed into the
# flag it actually is once Bash removes the quotes. The letters preceding the
# flag's `n` in the commit pattern likewise exclude `-` (so matching cannot walk
# across a `--` into an unrelated long option like `--no-edit`/`--dry-run`) and
# m/c/C/F (since once one of those appears, everything after it in the token is
# that flag's value, not more clustered flags) — a genuine cluster like
# `-nm`/`-ns` still matches, since `n` itself isn't excluded.
# The `core.hooksPath` check runs against the RAW command, before any quote
# stripping: that stripping exists to protect commit-message prose, but a real
# `-c "core.hooksPath=..."` bypass is exactly the kind of standalone/glued
# quoted argument the stripping would otherwise erase the evidence for. Known,
# accepted trade-off: a commit message whose prose happens to contain the
# adjacency `-c core.hooksPath=` (e.g. describing this very guard) is blocked
# too — fails safe (blocks a legitimate commit, never permits a bypass); a
# blocked author can rephrase or use the sanctioned `GIT_ALLOW_PROTOCOL=1`.
# `jq -e` maps true -> exit 0.
(.tool_input.command // "") as $raw
| ($raw
   | gsub("(^|[[:space:]])\"[^\"]*\"([[:space:]]|$)"; " ")   # strip standalone "..." args
   | gsub("(^|[[:space:]])'[^']*'([[:space:]]|$)"; " ")      # strip standalone '...' args
   | gsub("(-[A-Za-z]*[mcCF])\"[^\"]*\""; "\(.captures[0].string)")  # drop glued -m/-c/-C/-F "value"
   | gsub("(-[A-Za-z]*[mcCF])'[^']*'"; "\(.captures[0].string)")     # drop glued -m/-c/-C/-F 'value'
   | gsub("[\"']"; "")                                       # drop any remaining quote chars
  ) as $c
| ($c | test("(^|[^A-Za-z0-9_])git[[:space:]][^;&|]*--no-verify"))
  or ($c | test("(^|[^A-Za-z0-9_])git[[:space:]](?:[^;&|]*[[:space:]])?commit\\b[^;&|]*[[:space:]]-[^-mcCF;&|[:space:]]*n"))
  or ($raw | test("(^|[^A-Za-z0-9_])git[[:space:]][^;&|]*-c[[:space:]]*[\"']?core\\.hookspath[[:space:]]*="; "i"))
