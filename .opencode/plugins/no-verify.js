// Blocks git commands that bypass the prek git hooks:
//   git ... --no-verify   or   git commit -n  (incl. clustered short flags like -nm)
//   or   git ... -c core.hooksPath=... (redirects hooks away entirely, case-insensitive
//   since git config keys are; `=` is required since that's git's own -c syntax).
// Port of .claude/hooks/no-verify.jq — quoted spans are stripped first, but only
// when they stand alone as a whole argument (bounded by whitespace/start/end),
// so a flag mentioned only inside a commit message (e.g. -m "note -n here") is
// not counted. A quoted span GLUED to a value-taking short flag (-m/-c/-C/-F,
// e.g. -m"free text") is then stripped whole too — its content is the flag's
// value, not further flags, so prose inside it (e.g. mentioning --no-verify) is
// never scanned. Any quote characters still remaining after that are dropped
// outright, reconstructing an actually quote-concatenated flag (e.g. -"n") into
// the flag it actually is once a shell would have removed the quotes. `commit`
// must be its own token (not a substring like `--grep=commit`) to avoid a false
// positive. The letters preceding the flag's `n` likewise exclude `-` (so
// matching cannot walk across a `--` into an unrelated long option like
// `--no-edit`/`--dry-run`) and m/c/C/F (since once one of those appears,
// everything after it in the token is that flag's value, not more clustered
// flags). A genuine cluster like `-nm`/`-ns` still matches, since `n` itself
// isn't excluded.
// The `core.hooksPath` check runs against the RAW command, before any quote
// stripping: that stripping exists to protect commit-message prose, but a real
// `-c "core.hooksPath=..."` bypass is exactly the kind of standalone/glued
// quoted argument the stripping would otherwise erase the evidence for. Known,
// accepted trade-off: a commit message whose prose happens to contain the
// adjacency `-c core.hooksPath=` (e.g. describing this very guard) is blocked
// too — fails safe (blocks a legitimate commit, never permits a bypass); a
// blocked author can rephrase or use the sanctioned `GIT_ALLOW_PROTOCOL=1`.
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

export const NoVerify = async () => {
  return {
    "tool.execute.before": async (input, output) => {
      if (input.tool !== "bash") return

      const raw = (output.args?.command ?? "").replace(/\\\n/g, "")
      const stripped = raw
        .replace(/(^|\s)"[^"]*"(\s|$)/g, " ") // strip standalone "..." args
        .replace(/(^|\s)'[^']*'(\s|$)/g, " ") // strip standalone '...' args
        .replace(/(-[A-Za-z]*[mcCF])"[^"]*"/g, "$1") // drop glued -m/-c/-C/-F "value"
        .replace(/(-[A-Za-z]*[mcCF])'[^']*'/g, "$1") // drop glued -m/-c/-C/-F 'value'
        .replace(/["']/g, "") // drop any remaining quote chars
      const strippedNoPathspecs = withoutTrailingPathspecs(stripped)

      const bypasses =
        /(^|[^A-Za-z0-9_])git\s[^;&|]*--no-verify/.test(strippedNoPathspecs) ||
        /(^|[^A-Za-z0-9_])git\s(?:[^;&|]*\s)?commit\b[^;&|]*\s-[^-mcCF;&|\s]*n/.test(strippedNoPathspecs) ||
        /(^|[^A-Za-z0-9_])git\s[^;&|]*-c\s*["']?core\.hookspath\s*=/i.test(raw) ||
        hidesGitInsideShellWrapper(raw)

      if (bypasses) {
        throw new Error(
          "Blocked: this git command bypasses the prek hooks (git --no-verify, git commit -n, " +
            "or git -c core.hooksPath=...). Re-run it without the bypass so fmt, clippy, tests, " +
            "coverage, and the secret scan run.",
        )
      }
    },
  }
}
