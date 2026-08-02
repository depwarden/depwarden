// Blocks git commands that bypass the prek git hooks:
//   git ... --no-verify   or   git commit -n  (incl. clustered short flags like -nm).
// Port of .claude/hooks/no-verify.jq — quoted spans are stripped first so a flag
// mentioned only inside a commit message (e.g. -m "note -n here") is not counted.
export const NoVerify = async () => {
  return {
    "tool.execute.before": async (input, output) => {
      if (input.tool !== "bash") return

      const stripped = (output.args?.command ?? "")
        .replace(/"[^"]*"/g, " ") // strip "double quoted" spans
        .replace(/'[^']*'/g, " ") // strip 'single quoted' spans

      const bypasses =
        /(^|[^A-Za-z0-9_])git\s[^;&|]*--no-verify/.test(stripped) ||
        /(^|[^A-Za-z0-9_])git\s[^;&|]*\bcommit\b[^;&|]*\s-[A-Za-z]*n/.test(stripped)

      if (bypasses) {
        throw new Error(
          "Blocked: this git command bypasses the prek hooks (git --no-verify, or git commit -n). " +
            "Re-run it without --no-verify / -n so fmt, clippy, tests, coverage, and the secret scan run.",
        )
      }
    },
  }
}
