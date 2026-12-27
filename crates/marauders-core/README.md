# marauders-core

The Rust core of [marauders-scrape](https://github.com/DonyNurArifR/marauders-scrape), a
library for collecting public web pages. It fetches pages, works out which method
each one needs, extracts fields and crawls within a site. When a site refuses or
challenges access, it stops and says why. It does not try to get around the refusal.

The API may change before 1.0.

## License

MIT OR Apache-2.0. The bundled Public Suffix List (`data/`) is MPL-2.0; see
`data/NOTICE.txt`.
