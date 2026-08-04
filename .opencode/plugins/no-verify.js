// Blocks git commands that bypass the prek git hooks:
//   git ... --no-verify   or   git commit -n  (incl. clustered short flags like -nm)
//   or   git ... -c core.hooksPath=...   or   git ... --config-env=core.hooksPath=...
//   (both redirect hooks away entirely, case-insensitive since git config keys
//   are; `=` is required since that's git's own -c/--config-env syntax).
// Port of .claude/hooks/no-verify.jq — a quoted span is stripped ONLY when it
// is the value of a value-taking short flag (-m/-c/-C/-F), glued or
// space-separated (e.g. -m"free text" / -m "free text") — its content is that
// flag's value, not further flags, so prose inside it (e.g. mentioning
// --no-verify) is never scanned. A quoted span that is its OWN standalone
// argument (e.g. `git commit "-n"`, `git commit "--no-verify"`) is
// deliberately NOT stripped: after a shell removes the quotes it is a real
// flag, so treating it as inert prose would let it bypass the guard. `commit`
// must be its own token (not a substring like `--grep=commit`) to avoid a
// false positive. The value's closing quote must be followed by whitespace,
// `;`, `&`, `|`, or end-of-string — not just whitespace — so a message value
// glued directly to the next command (`git commit -m "..." ;next` with no
// space) is still recognized as the flag's value instead of leaking into the
// bypass scan. Any quote characters still remaining after the flag-value
// stripping are dropped outright (not the whole span), which both
// reconstructs an actually quote-concatenated flag (e.g. -"n") into the flag
// it actually is once a shell would have removed the quotes, AND exposes a
// standalone quoted flag as plain text so the patterns below catch it. The
// letters preceding the flag's `n` likewise exclude `-` (so matching cannot
// walk across a `--` into an unrelated long option like `--no-edit`/
// `--dry-run`) and m/c/C/F (since once one of those appears, everything after
// it in the token is that flag's value, not more clustered flags). A genuine
// cluster like `-nm`/`-ns` still matches, since `n` itself isn't excluded.
// The `core.hooksPath` check runs against a version of the RAW command with
// only quote characters removed (not spans, and not routed through the
// flag-value stripping above, which would erase a `-c "core.hooksPath=..."`
// value as if it were an ordinary git -c config value) — so a key with a
// quote concatenated into the middle of it (e.g. `-c core.hooks"Path"=/dev/
// null`) is reassembled into the literal key it becomes once a shell removes
// the quotes. Known, accepted trade-off: a commit message whose prose happens
// to contain the adjacency `-c core.hooksPath=` (e.g. describing this very
// guard) is blocked too — fails safe (blocks a legitimate commit, never
// permits a bypass); a blocked author can rephrase or use the sanctioned
// `GIT_ALLOW_PROTOCOL=1`.
// Backslash-newline shell line continuations (e.g. `--no-\` + newline + `verify`)
// are collapsed before any of the above so a continuation can't split a flag
// across the regex's literal-token matching. A `bash`/`sh`/`zsh`/`dash -c ...`
// or `eval ...` wrapper can hide an arbitrary git invocation (including one
// entirely inside a quoted argument, which the quote-stripping above would
// otherwise erase the evidence for) — rather than trying to parse into it,
// any such wrapper mentioning `git` at all fails closed and is blocked
// outright.
// A standalone `--` token (Git's end-of-options delimiter) turns everything
// after it in that same segment into pathspecs, not flags — so `git commit
// -- --no-verify` names a file, it doesn't bypass anything. Each `;`/`&`/`|`
// -delimited segment is truncated at its first standalone `--` before the
// --no-verify/commit -n patterns run, so trailing pathspec text can't trigger
// a false positive. A `--` glued to more text (e.g. `--no-verify` itself) is
// untouched, since it isn't followed by whitespace/end.
const hidesGitInsideShellWrapper = (raw) =>
  (/(^|[^A-Za-z0-9_])(bash|sh|zsh|dash)\s+-[A-Za-z]*c[A-Za-z]*(\s|$)/.test(raw) ||
    /(^|[^A-Za-z0-9_])eval(\s|$)/.test(raw)) &&
  /(^|[^A-Za-z0-9_])git(\s|$)/.test(raw)

const withoutTrailingPathspecs = (command) =>
  command
    .split(/[;&|]/)
    .map((segment) => segment.replace(/(^|\s)--(\s|$)[\s\S]*/, ""))
    .join(";")

const redirectsHooksPath = (dequoted) =>
  /(^|[^A-Za-z0-9_])git\s[^;&|]*-c\s*core\.hookspath\s*=/i.test(dequoted) ||
  /(^|[^A-Za-z0-9_])git\s[^;&|]*--config-env[\s=]*core\.hookspath\s*=/i.test(dequoted)

const isBypass = (raw) => {
  const stripped = raw
    .replace(/(-[A-Za-z]*[mcCF])\s*"[^"]*"([\s;&|]|$)/g, "$1$2") // -m/-c/-C/-F "value" (glued or spaced)
    .replace(/(-[A-Za-z]*[mcCF])\s*'[^']*'([\s;&|]|$)/g, "$1$2") // -m/-c/-C/-F 'value' (glued or spaced)
    .replace(/["']/g, "") // drop any remaining quote chars
  const strippedNoPathspecs = withoutTrailingPathspecs(stripped)
  const dequoted = raw.replace(/["']/g, "")

  return (
    /(^|[^A-Za-z0-9_])git\s[^;&|]*--no-verify/.test(strippedNoPathspecs) ||
    /(^|[^A-Za-z0-9_])git\s(?:[^;&|]*\s)?commit\b[^;&|]*\s-[^-mcCF;&|\s]*n/.test(strippedNoPathspecs) ||
    redirectsHooksPath(dequoted) ||
    hidesGitInsideShellWrapper(raw)
  )
}

export const NoVerify = async () => {
  return {
    "tool.execute.before": async (input, output) => {
      if (input.tool !== "bash") return

      const raw = (output.args?.command ?? "").replace(/\\\n/g, "")

      if (isBypass(raw)) {
        throw new Error(
          "Blocked: this git command bypasses the prek hooks (git --no-verify, git commit -n, " +
            "git -c/--config-env core.hooksPath=..., or a bash/sh/zsh/dash -c / eval wrapper " +
            "hiding a git invocation). Re-run it without the bypass so fmt, clippy, tests, " +
            "coverage, and the secret scan run.",
        )
      }
    },
  }
}
