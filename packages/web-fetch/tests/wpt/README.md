# Vendored web-platform-tests data

Copied unmodified from [web-platform-tests](https://github.com/web-platform-tests/wpt) at
revision `3a047195e4f0495c684b970a61523c9f66ccafad` (BSD 3-Clause, see `LICENSE.md`):

| File | Upstream path |
| --- | --- |
| `data-urls/data-urls.json` | `fetch/data-urls/resources/data-urls.json` |
| `data-urls/base64.json` | `fetch/data-urls/resources/base64.json` |
| `mimesniff/mime-types.json` | `mimesniff/mime-types/resources/mime-types.json` |
| `mimesniff/generated-mime-types.json` | `mimesniff/mime-types/resources/generated-mime-types.json` |
| `content-type/content-types.json` | `fetch/content-type/resources/content-types.json` |

To refresh, download each upstream path from
`https://raw.githubusercontent.com/web-platform-tests/wpt/<revision>/<path>` over the file
here, update the revision above, and run `cargo test -p bmux_web_fetch`.
