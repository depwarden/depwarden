# True when the Bash command is a git invocation that bypasses the git hooks:
#   git ... --no-verify   or   git commit -n (incl. clustered short flags like -nm).
# Intervening git options are tolerated in both patterns, so `git --no-pager
# commit -n` / `git -c core.hooksPath=/dev/null commit -n` are still caught.
# Quoted spans are stripped first so a flag mentioned only inside a commit
# message (e.g. -m "note -n here") is not counted. `jq -e` maps true -> exit 0.
(.tool_input.command // "")
| gsub("\"[^\"]*\""; " ")            # strip "double quoted" spans
| gsub("'[^']*'"; " ")               # strip 'single quoted' spans
| . as $c
| ($c | test("(^|[^A-Za-z0-9_])git[[:space:]][^;&|]*--no-verify"))
  or ($c | test("(^|[^A-Za-z0-9_])git[[:space:]][^;&|]*commit[^;&|]*[[:space:]]-[A-Za-z]*n"))
