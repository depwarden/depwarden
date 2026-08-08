---
name: jina-fallback
description: Use Jina Reader when WebFetch fails or returns incomplete content.
---

# Jina Reader Fallback

Prepend URL with `https://r.jina.ai/` to get clean markdown.

**Rate limit**: 20 RPM free, 500 RPM with free API key (jina.ai/api-dashboard).

## Fetch

```bash
mkdir -p .jina-fetched
curl "https://r.jina.ai/https://example.com/path" -o .jina-fetched/out.md
```

**Always quote** the URL — `?`, `&`, etc. break unquoted shells.

## If It Fails

1. Retry once after a short wait
2. If already-fetched HTML is on disk, convert it locally with `pandoc -f html -t markdown`
3. Report the failure to the user — do not fetch the URL directly (a plain `curl` bypasses Jina's SSRF protections and can reach loopback/link-local/private-network addresses)
