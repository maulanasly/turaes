# turaes-proxy

Routes hostnames to apps through an in-process [Pingora](https://github.com/cloudflare/pingora) proxy. The proxy itself needs the `pingora` feature and Linux.

This is an internal part of [turaes](https://github.com/maulanasly/turaes), a
self-hosted deployment platform that runs apps without Docker. It is published
so that `cargo install turaes` works. Its API can change in any release.
