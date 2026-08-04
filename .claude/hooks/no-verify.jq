# True when the Bash command is a git invocation that bypasses the git hooks:
#   git ... --no-verify   or   git commit -n (incl. clustered short flags like -nm)
#   or   git ... -c core.hooksPath=...   or   git ... --config-env=core.hooksPath=...
#   (both redirect hooks away entirely, case-insensitive since git config keys
#   are; `=` is required since that's git's own -c/--config-env syntax).
# Intervening git options are tolerated in all three patterns, so `git --no-pager
# commit -n` / `git -c core.hooksPath=/dev/null commit -n` are still caught, and
# `commit` must be its own token (not a substring like `--grep=commit`) to avoid
# a false positive there.
# A quoted span is stripped ONLY when it is the value of a value-taking short
# flag (-m/-c/-C/-F), glued or space-separated (e.g. -m"free text" / -m "free
# text") — its content is that flag's value, not further flags, so prose
# inside it (e.g. mentioning --no-verify) is never scanned. A quoted span that
# is its OWN standalone argument (e.g. `git commit "-n"`, `git commit
# "--no-verify"`) is deliberately NOT stripped: after Bash removes the quotes
# it is a real flag, so treating it as inert prose would let it bypass the
# guard. The value's closing quote must be followed by whitespace, `;`, `&`,
# `|`, or end-of-string — not just whitespace — so a message value glued
# directly to the next command (`git commit -m "..." ;next` with no space) is
# still recognized as the flag's value instead of leaking into the bypass
# scan. Any quote characters still remaining after the flag-value stripping
# are dropped outright (not the whole span), which both reconstructs an
# actually quote-concatenated flag (e.g. -"n", --no-"verify") into the flag it
# actually is once Bash removes the quotes, AND exposes a standalone quoted
# flag as plain text so the patterns below catch it. The letters preceding the
# flag's `n` in the commit pattern likewise exclude `-` (so matching cannot walk
# across a `--` into an unrelated long option like `--no-edit`/`--dry-run`) and
# m/c/C/F (since once one of those appears, everything after it in the token is
# that flag's value, not more clustered flags) — a genuine cluster like
# `-nm`/`-ns` still matches, since `n` itself isn't excluded.
# The `core.hooksPath` check runs against a version of the RAW command with
# only quote CHARACTERS removed (not spans, and not routed through the
# flag-value stripping above, which would erase a `-c "core.hooksPath=..."`
# value as if it were an ordinary git -c config value) — so a key with a quote
# concatenated into the middle of it (e.g. `-c core.hooks"Path"=/dev/null`) is
# reassembled into the literal key it becomes once Bash removes the quotes.
# Known, accepted trade-off: a commit message whose prose happens to contain
# the adjacency `-c core.hooksPath=` (e.g. describing this very guard) is
# blocked too — fails safe (blocks a legitimate commit, never permits a
# bypass); a blocked author can rephrase or use the sanctioned
# `GIT_ALLOW_PROTOCOL=1`.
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
   | gsub("(?<flag>-[A-Za-z]*[mcCF])[[:space:]]*\"[^\"]*\"(?<tail>[[:space:];&|]|$)"; "\(.flag)\(.tail)")  # -m/-c/-C/-F "value" (glued or spaced)
   | gsub("(?<flag>-[A-Za-z]*[mcCF])[[:space:]]*'[^']*'(?<tail>[[:space:];&|]|$)"; "\(.flag)\(.tail)")     # -m/-c/-C/-F 'value' (glued or spaced)
   | gsub("[\"']"; "")                                       # drop any remaining quote chars
  ) as $c
| ($c
   | [splits("[;&|]")]
   | map(sub("(^|[[:space:]])--([[:space:]]|$).*"; ""; "m"))  # jq/Oniguruma: "m" makes . cross newlines (not "s")
   | join(";")
  ) as $c_no_pathspec
| ($normalized | gsub("[\"']"; "")) as $dequoted
| ($c_no_pathspec | test("(^|[^A-Za-z0-9_])git[[:space:]][^;&|]*--no-verify"))
  or ($c_no_pathspec | test("(^|[^A-Za-z0-9_])git[[:space:]](?:[^;&|]*[[:space:]])?commit\\b[^;&|]*[[:space:]]-[^-mcCF;&|[:space:]]*n"))
  or ($dequoted | test("(^|[^A-Za-z0-9_])git[[:space:]][^;&|]*-c[[:space:]]*core\\.hookspath[[:space:]]*="; "i"))
  or ($dequoted | test("(^|[^A-Za-z0-9_])git[[:space:]][^;&|]*--config-env[[:space:]=]*core\\.hookspath[[:space:]]*="; "i"))
  or (
    ($normalized | test("(^|[^A-Za-z0-9_])(bash|sh|zsh|dash)[[:space:]]+-[A-Za-z]*c[A-Za-z]*([[:space:]]|$)"))
    or ($normalized | test("(^|[^A-Za-z0-9_])eval([[:space:]]|$)"))
   ) and ($normalized | test("(^|[^A-Za-z0-9_])git([[:space:]]|$)"))
