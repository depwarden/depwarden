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
# Backslash-newline shell line continuations (e.g. `--no-\` + newline + `verify`)
# are collapsed before any of the above so a continuation can't split a flag
# across the regex's literal-token matching. A `bash`/`sh`/`zsh`/`dash -c ...`
# or `eval ...` wrapper can hide an arbitrary git invocation (including one
# entirely inside a quoted argument, which the quote-stripping above would
# otherwise erase the evidence for) — rather than trying to parse into it,
# any such wrapper mentioning `git` at all fails closed and is blocked
# outright.
# The capture groups feeding `\(...)` interpolation in `gsub` MUST be named
# (`(?<name>...)`) — unnamed groups never populate `.captures`, silently
# interpolating `null` and erasing the flag they were meant to preserve.
# A standalone `--` token (Git's end-of-options delimiter) turns everything
# after it in that same segment into pathspecs, not flags — so `git commit
# -- --no-verify` names a file, it doesn't bypass anything. Each `;`/`&`/`|`
# -delimited segment is truncated at its first standalone `--` before the
# --no-verify/commit -n patterns run, so that trailing pathspec text can't
# trigger a false positive. A `--` glued to more text (e.g. `--no-verify`
# itself) is untouched, since it isn't followed by whitespace/end.
# `jq -e` maps true -> exit 0.
(.tool_input.command // "") as $raw
| ($raw | gsub("\\\\\n"; "")) as $normalized
| ($normalized
   | gsub("(^|[[:space:]])\"[^\"]*\"([[:space:]]|$)"; " ")   # strip standalone "..." args
   | gsub("(^|[[:space:]])'[^']*'([[:space:]]|$)"; " ")      # strip standalone '...' args
   | gsub("(?<flag>-[A-Za-z]*[mcCF])\"[^\"]*\""; "\(.flag)")  # drop glued -m/-c/-C/-F "value"
   | gsub("(?<flag>-[A-Za-z]*[mcCF])'[^']*'"; "\(.flag)")     # drop glued -m/-c/-C/-F 'value'
   | gsub("[\"']"; "")                                       # drop any remaining quote chars
  ) as $c
| ($c
   | [splits("[;&|]")]
   | map(sub("(^|[[:space:]])--([[:space:]]|$).*"; ""; "m"))  # jq/Oniguruma: "m" makes . cross newlines (not "s")
   | join(";")
  ) as $c_no_pathspec
| ($c_no_pathspec | test("(^|[^A-Za-z0-9_])git[[:space:]][^;&|]*--no-verify"))
  or ($c_no_pathspec | test("(^|[^A-Za-z0-9_])git[[:space:]](?:[^;&|]*[[:space:]])?commit\\b[^;&|]*[[:space:]]-[^-mcCF;&|[:space:]]*n"))
  or ($normalized | test("(^|[^A-Za-z0-9_])git[[:space:]][^;&|]*-c[[:space:]]*[\"']?core\\.hookspath[[:space:]]*="; "i"))
  or (
    ($normalized | test("(^|[^A-Za-z0-9_])(bash|sh|zsh|dash)[[:space:]]+-[A-Za-z]*c[A-Za-z]*([[:space:]]|$)"))
    or ($normalized | test("(^|[^A-Za-z0-9_])eval([[:space:]]|$)"))
   ) and ($normalized | test("(^|[^A-Za-z0-9_])git([[:space:]]|$)"))
