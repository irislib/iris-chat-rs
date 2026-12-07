UI copy: concise, normie/granny-friendly. Prefer "Link this device", "secret key", "user ID", "message server"; avoid filler explainers and protocol jargon (`npub`, `nsec`, owner, roster, relay, hex, QR) unless essential.

Private communication must preserve metadata privacy as well as forward secrecy.
Private relay publishing must use separate send-only connections with fresh
anonymous authentication. Never reuse account-authenticated or receiving
connections, including on retries or authentication failure.
Public profile and device discovery must share one read connection per message
server using the existing subscription infrastructure. Keep discovery anonymous
and separate from account-authenticated connections and private publication;
never authenticate those queries with an account or device identity. Separate
sockets on the same IP address do not provide network unlinkability.
The same boundary applies to FIPS providers and nearby forwarding: a provider
must not learn a public sender identity together with a recipient tag or a
peer-discovery filter. Payload encryption alone does not hide those fields.
Live FIPS connections to the intended recipient may use device identities, as
may trusted same-account device sync. This does not authorize identified
publication, discovery, or store-and-forward delivery through unrelated peers.
Attachment hashes also reveal relationships: unrelated provider reads must use
anonymous endpoints, and identified private caches must reject unrelated peers
before looking up a requested hash. Test both fetches and active cache probes.
User-to-user relay traffic must use double-ratchet sessions and their invite
handshakes. Never reveal the identities of both participants through event
signers, tags, notification filters, authentication, or correlations between them.
Prefer invite/session keys over identity keys. Message events (kind 1060) never
name a recipient: their tags are exactly the version and header, and the target
device stays in local delivery metadata (the publish effect and the outbox
row). A recipient tag would let a message server link deliveries, and each
group fanout burst, to the receiving devices. Do not subscribe to message
events by recipient either. Only an invite response names a target: the
invite's ephemeral key. Envelopes from older clients that still tag a recipient
are read, never written or republished. Keep caller
and contact authorization on device, after authenticated decryption. FIPS remains
available for live traffic. Delivery and cold-start fixes must not weaken this
boundary; do not retain an identity-leaking compatibility fallback.
Ordinary group messages use one anonymous group sender event signed by the
sending device's private per-group sender key. Read those authors only after
private key distribution and current membership checks, using an isolated
anonymous read connection. Keep group authors out of identified push, nearby
discovery and device-authenticated filters. Signed rosters, key distribution
and group repair travel inside recipient-specific ratchets.
Changes to these paths require wire-level tests that inspect serialized events
and subscription requests for identity leakage, including first contact,
restarts, retries, calls, and group key distribution. Successful encryption and
decryption alone do not establish metadata privacy.

For app releases, add the exact tagged GitHub, Apple, and Zapstore sections to
`RELEASE_NOTES.md`. Follow `RELEASE.md`; build and sign releases locally from
the exact tagged commit (`scripts/local-release`), verify against the canonical
manifest, and promote those unchanged binaries to Hashtree/Haps, Homebrew,
Zapstore, and Apple (`scripts/distribute`, `scripts/ios-distribute.py`). GitHub
Releases is an optional mirror only — never require GitHub Actions builds or
`gh` attestations.
