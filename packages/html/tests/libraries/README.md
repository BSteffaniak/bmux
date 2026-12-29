# Conformance libraries

Unmodified third-party bundles the script conformance tests (`tests/libraries.rs`),
the framework tests (`tests/frameworks.rs`, `tests/web_components.rs`) and the web compatibility tests
(`tests/web_compat.rs`) run. They are test fixtures only and are not packaged with the crate. Each file
is the exact npm release artifact:

| File | npm package and path | SHA-256 | License |
| --- | --- | --- | --- |
| `chart-4.4.1.umd.js` | `chart.js@4.4.1` `dist/chart.umd.js` | `74401d738dd3e03ee5dfb3b6841210fe2c4ead8a960c4011ca4ba0b78a9fd8f3` | MIT (`licenses/chart.js-LICENSE.md`) |
| `d3-7.9.0.min.js` | `d3@7.9.0` `dist/d3.min.js` | `f2094bbf6141b359722c4fe454eb6c4b0f0e42cc10cc7af921fc158fceb86539` | ISC (`licenses/d3-LICENSE`) |
| `mermaid-10.9.1.min.js` | `mermaid@10.9.1` `dist/mermaid.min.js` | `61b335a46df05a7ce1c98378f60e5f3e77a7fb608a1056997e8a649304a936d6` | MIT (`licenses/mermaid-LICENSE`) |
| `react-18.3.1.production.min.js` | `react@18.3.1` `umd/react.production.min.js` | `d949f1c3687aedadcedac85261865f29b17cd273997e7f6b2bfc53b2f9d4c4dd` | MIT (`licenses/react-LICENSE`) |
| `react-dom-18.3.1.production.min.js` | `react-dom@18.3.1` `umd/react-dom.production.min.js` | `35f4f974f4b2bcd44da73963347f8952e341f83909e4498227d4e26b98f66f0d` | MIT (`licenses/react-dom-LICENSE`) |
| `preact-10.24.3.mjs` | `preact@10.24.3` `dist/preact.mjs` | `9ba8bb591b0c9a72132ff65a76e69c5a4e49cf71721b47b659f3243658bde05b` | MIT (`licenses/preact-LICENSE`) |
| `preact-hooks-10.24.3.mjs` | `preact@10.24.3` `hooks/dist/hooks.mjs` | `896fc8e546b96c3fca29743b493293820ad4e76396fd36ff05f18a52eaf303e1` | MIT (`licenses/preact-LICENSE`) |
| `vue-3.5.13.global.prod.js` | `vue@3.5.13` `dist/vue.global.prod.js` | `c459ba7cc8db65c982589fa5d64c7ff478877e8e5b0fd75683207cec6a4e89e8` | MIT (`licenses/vue-LICENSE`) |
| `lit-html-3.3.3.js` | `lit-html@3.3.3` `lit-html.js` | `b878e7f95dec8a9b6e9b217faca6b6a11bad82ebc44c0caa77419ed83edd81f2` | BSD-3-Clause (`licenses/lit-LICENSE`) |
| `lit-element-4.2.2.js` | `lit-element@4.2.2` `lit-element.js` | `ee09e38303bb39c36959a961fb0a52663c798ee44493914472c3a61e84e55e3c` | BSD-3-Clause (`licenses/lit-LICENSE`) |
| `reactive-element-2.1.2.js` | `@lit/reactive-element@2.1.2` `reactive-element.js` | `76e9815ec67d16684bff1444224bf62532d6318dbd8f25e7c1e9546158b1335f` | BSD-3-Clause (`licenses/lit-LICENSE`) |
| `reactive-element-css-tag-2.1.2.js` | `@lit/reactive-element@2.1.2` `css-tag.js` | `902f8d23ab8fb24afe05596988c22941f080ab58d263e419877006e58ea6c366` | BSD-3-Clause (`licenses/lit-LICENSE`) |
| `htmx-2.0.11.min.js` | `htmx.org@2.0.11` `dist/htmx.min.js` | `d6fdc75f204e6bdefa99b69bf1e6d4ac69b8a364f77929f45c13476b4000f717` | 0BSD (`licenses/htmx-LICENSE`) |
| `alpine-3.17.6.min.js` | `alpinejs@3.17.6` `dist/cdn.min.js` | `ec12bbfe1107631b4947819a300ba3a10d648ce440902b66e791f97c044c23fe` | MIT (`licenses/alpine-LICENSE.md`, from the repository: the package has none) |
| `hyperchad-d0eb3ba5.min.js` | not on npm: HyperChad's browser runtime as `bmux.dev` serves it (`/js/hyperchad-326c0ed7aa.min.js`, built from MoosicBox `packages/hyperchad/renderer/vanilla_js/web`; it logs build id `d0eb3ba554e6473aafdfc8854f0e90ff04ae945e`) | `35249b14b79ec32d784d7da032c7559a26f4ee517480291c64a2466b6eb49273` | MPL-2.0 (the same author and license as this repository, `LICENSE`) |

To refresh one, download the package tarball from the npm registry
(`https://registry.npmjs.org/<name>/-/<name>-<version>.tgz`), copy the listed
path and its `LICENSE` here unmodified, and update the table and the file names
the tests use. HyperChad's runtime is refreshed from a HyperChad site (its
`<script src="/js/hyperchad-*.min.js">`) or a MoosicBox build of
`packages/hyperchad/renderer/vanilla_js`.
