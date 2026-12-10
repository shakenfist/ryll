# shakenfist-spice-rdp

RDP frontend for the
[ryll](https://github.com/shakenfist/ryll) SPICE client. It
serves a SPICE session to stock RDP clients, so a desktop can be
reached from machines with no SPICE client. This is what backs
ryll's `--rdp` mode. It has been tested with FreeRDP; other
clients, such as mstsc on Windows and the RDP apps on macOS, iOS
and Android, are expected to work but have not been tried.

It serves the guest's display, keyboard and mouse input, cursor
shapes, desktop resize, text clipboard (both ways) and audio.

It is a reachability fallback, not a better path. The session
is transcoded from SPICE to RDP on the serving side, which costs
CPU there, and the RDP client cannot use SPICE features such as
USB redirection and folder sharing. Users who can run a SPICE
client should.

The RDP server is
[IronRDP](https://github.com/Devolutions/IronRDP)'s
`ironrdp-server`, pinned to its 0.13 release; IronRDP's server
API changes between minor releases, so moving to a newer one is
a deliberate upgrade. The crate builds on
[shakenfist-spice-renderer](https://github.com/shakenfist/ryll)
for the session's surfaces and input.

## TLS crypto provider

The crate enables no rustls crypto provider feature, so it adds no
crypto library to your build. Install one process-wide before the
first TLS connection, for example
`rustls::crypto::aws_lc_rs::default_provider().install_default()`;
without one, `TlsIdentity::acceptor` returns an error saying so.

## Source

Developed as part of the
[ryll](https://github.com/shakenfist/ryll) SPICE client.
Internal consumers within the shakenfist project depend on this
crate via workspace paths.

## License

Apache-2.0
