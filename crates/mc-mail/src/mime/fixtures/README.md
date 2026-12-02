# MIME / HTML fixtures

Deliberately hostile inputs for the AC-M1-10 evidence (净化的「前」用例).

| File | Used by | What it carries |
|---|---|---|
| `hostile.eml` | `mime::parse::tests::hostile_message_parses_into_owned_values` | RFC 2047 subject + display name, plain/HTML alternative, inline `cid:` image, a real PDF attachment, an unfiltered header (`X-Unfiltered`), `In-Reply-To` / `References`, and a hostile HTML body (`<script>`, remote `<img>`) |
| `hostile.html` | `mime::sanitize::tests::hostile_fixture_loses_every_executable_construct` | `<script>`, `<iframe>`, `<object>`, `<embed>`, `<svg onload>`, `on*` handlers (`onload`/`onclick`), `javascript:` hrefs (plain, tab-split, entity-split), a `data:text/html` href, a remote tracking `<img>`, a `<style>` with a remote `url()`, and one safe `cid:` image plus one safe `https:` link |

The sanitised ("后") expectations live in the two tests: no executable element,
no event attribute, no disallowed scheme, no remote sub-resource, and
`remote_content_blocked == true` with the removed-URL count.
