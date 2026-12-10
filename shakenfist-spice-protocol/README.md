# shakenfist-spice-protocol

Pure-Rust SPICE protocol primitives. The types and helpers
needed to implement a SPICE client, server, or proxy in Rust:

- **`constants`** — SPICE magic, version, capability flags,
  `ChannelType`, `SpiceError`, `ImageType`, `NotifySeverity`,
  and the message-type opcode constants for every channel
  direction (main / display / inputs / cursor / spicevmc).
- **`messages`** — wire-format types implementing the
  `WireType` trait (a bounds-checked `read` and an infallible
  `write`) for every SPICE message type ryll knows about, in
  per-channel submodules (common, main, display, cursor, inputs,
  vd_agent). The types cover both directions, so a server or
  proxy can build the messages a client reads.
- **`link`** — SPICE link handshake (`SpiceLinkMess`,
  `SpiceLinkReply`, `perform_link`, `perform_auth`, and
  `perform_link_with_caps` to advertise caller-chosen,
  possibly multi-word, capabilities instead of the defaults),
  `SpiceStream` (a Plain/TLS wrapper), and the
  `encrypt_password` helper for SPICE password auth
  (RSA-OAEP + SHA1).
- **`client`** — `SpiceClient` for managing SPICE channel
  connections (TLS/TCP, keepalive, link handshake, auth;
  `connect_channel_with_caps` forwards caller-chosen
  capabilities and returns the server's `SpiceLinkReply`),
  configured via a narrow [`ConnectionConfig`] struct so it
  can be driven from contexts other than ryll's CLI. Setting
  `ConnectionConfig::proxy` tunnels the connection through an
  HTTP CONNECT proxy (e.g. Proxmox VE's `spiceproxy`); a
  tunnelled connection requires both `tls_port` and
  `host_subject`, which `SpiceClient::new` enforces.
- **`proxy`** — `HttpProxy` and `parse_proxy_uri` for a
  `proxy=` URI (spice-gtk's rules: optional `http://` scheme,
  default port 3128, bracketed IPv6 hosts; `https://` and
  `user:pass@` credentials are parsed and refused), plus the
  HTTP CONNECT request/response exchange `SpiceClient` runs
  when a proxy is set.
- **`logging`** — protocol-traffic logging helpers and a
  `message_names` lookup module for every channel direction.

The crate does not implement per-channel message handling;
decoding display updates, playing audio, or rendering cursors
is the caller's job. This crate gives you the bytes on and
off the wire, plus the connection plumbing, and stops there.

## TLS crypto provider

The crate enables no rustls crypto provider feature, so it adds no
crypto library to your build. Install one process-wide before the
first TLS connection, for example
`rustls::crypto::aws_lc_rs::default_provider().install_default()`;
without one, `SpiceClient::new` with a `tls_port` returns an error saying so.

## Source

Extracted from the
[ryll](https://github.com/shakenfist/ryll) SPICE client.
Internal consumers within the shakenfist project (ryll and
the planned Rust rewrite of the kerbside SPICE proxy) depend
on this crate via workspace paths; external consumers should
use `cargo add shakenfist-spice-protocol`.

## License

Apache-2.0
