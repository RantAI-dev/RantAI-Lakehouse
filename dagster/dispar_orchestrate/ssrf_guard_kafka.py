"""dagster/dispar_orchestrate/ssrf_guard_kafka.py -- Kafka's bootstrap
host is not the only host the client ever dials. After connecting to ANY
bootstrap broker, `kafka-python`
(like every Kafka client) asks for cluster metadata and then dials
whatever "advertised listener" addresses that metadata names for each
partition's leader/replicas -- addresses the BROKER chooses, not the
operator who configured `dial.bootstrapServers`. A cluster reachable at
a public bootstrap address can advertise an internal address for its
real data brokers; `ssrf_guard.resolve_checked` on the bootstrap host
alone never inspects those. This module checks EVERY broker address a
metadata response names, via the SAME resolve_checked rule, before
`adapters/kafka.py` is allowed to call `.poll()` even once -- an early,
readable pre-check, NOT the only defence: `ssrf_guard.checking_resolver`
(`ssrf_guard.py`) covers the mid-batch reconnect window this one-shot
check alone cannot.

Fail-closed: ANY single advertised broker failing the check aborts the
WHOLE batch (no partial consumption from "the brokers that happened to
be safe") -- a cluster that advertises even one internal address is
refused outright, since there is no way to know in advance which
partition's data the caller's topic actually needs without already
trusting the (unsafe) metadata.
"""

from __future__ import annotations

import ipaddress
from dataclasses import dataclass

from dispar_orchestrate.adapters.sql import _validate_hostname
from dispar_orchestrate.ssrf_guard import ResolvedAddress, resolve_checked as _default_resolve_checked

#: The port kafka-python uses when a broker entry has no explicit port.
KAFKA_DEFAULT_PORT = 9092


def _parse_bootstrap_port(raw: str) -> int:
    if not raw.isdigit():
        raise ValueError(f"bootstrapServers port {raw!r} must be a number from 1 to 65535")
    port = int(raw)
    if not 1 <= port <= 65535:
        raise ValueError(f"bootstrapServers port {raw!r} must be a number from 1 to 65535")
    return port


def _parse_bootstrap_entry(entry: str) -> tuple[str, int]:
    """One bootstrap server as `(host, port)` -- `host:port`, bracketed
    `[ipv6]:port`, or a bare IPv6 literal with the default port.

    Mirrors `kafka_bootstrap_host_ports` in
    `rust/crates/lakehouse-store/src/ingest_spec.rs` (`SEC-108`): a bare
    `::1` is an address, never split into the host `":"` and port `"1"`."""
    entry = entry.strip()
    if not entry:
        raise ValueError("bootstrapServers entry must be host:port-shaped")
    if entry.startswith("["):
        host, sep, rest = entry[1:].partition("]")
        if not sep or not host:
            raise ValueError(f"bootstrapServers entry {entry!r} must be host:port-shaped")
        if rest == "":
            return host, KAFKA_DEFAULT_PORT
        if not rest.startswith(":"):
            raise ValueError(f"bootstrapServers entry {entry!r} must be host:port-shaped")
        return host, _parse_bootstrap_port(rest[1:])
    try:
        parsed = ipaddress.ip_address(entry)
    except ValueError:
        parsed = None
    if isinstance(parsed, ipaddress.IPv6Address):
        return entry, KAFKA_DEFAULT_PORT
    if ":" not in entry:
        raise ValueError(f"bootstrapServers entry {entry!r} must be host:port-shaped")
    host, port_s = entry.rsplit(":", 1)
    if not host:
        raise ValueError(f"bootstrapServers entry {entry!r} must be host:port-shaped")
    return host, _parse_bootstrap_port(port_s)


def parse_bootstrap_servers(servers: list[str]) -> list[tuple[str, int]]:
    """Every bootstrap endpoint named by `dial.bootstrapServers`, splitting
    comma-separated entries as Kafka accepts them (`SEC-108`)."""
    endpoints: list[tuple[str, int]] = []
    for raw in servers:
        if not isinstance(raw, str):
            raise ValueError("bootstrapServers entries must be strings")
        for component in raw.split(","):
            endpoints.append(_parse_bootstrap_entry(component))
    return endpoints


def check_bootstrap_servers(
    servers: list[str], *, resolve_checked=_default_resolve_checked
) -> list[ResolvedAddress]:
    """Resolve-and-check EVERY operator-supplied bootstrap broker before a
    load dials one (`SEC-108`, QA `LH-SEC-15-07`).

    The API checks bootstrap servers on save; this is the fail-closed
    re-check at load time, for a stored dial that predates that check or a
    name whose DNS changed since the save. Raises `ValueError` for a
    malformed entry and `SsrfBlocked` for a refused address, before any
    consumer is constructed."""
    endpoints = parse_bootstrap_servers(servers)
    for host, _port in endpoints:
        _validate_hostname("bootstrapServers", host)
    return [resolve_checked(host, port) for host, port in endpoints]


@dataclass(frozen=True)
class BrokerMetadata:
    """The subset of a Kafka `Metadata` response this guard needs:
    every broker address the cluster currently advertises. Built by
    `adapters/kafka.py` from `kafka-python`'s `KafkaConsumer._client.
    cluster.brokers()` -- kept as its own small, independently-testable
    type so this module never imports `kafka-python` itself (no
    network-capable dependency in a pure-logic test module)."""

    brokers: list[tuple[str, int]]


def check_all_advertised_brokers(
    metadata: BrokerMetadata, *, resolve_checked=_default_resolve_checked
) -> list[ResolvedAddress]:
    """Resolve-and-check EVERY broker `metadata` names. Raises
    `SsrfBlocked` (propagated from `resolve_checked`) on the first
    blocked address found -- the caller (`adapters/kafka.py`) never
    calls `.poll()` unless this returns successfully for the FULL,
    current broker list, re-checked on every micro-batch run (not
    cached across runs, since a cluster's advertised addresses can
    change between runs -- DNS/config drift, not just DNS TTL).

    `_validate_hostname` (the Python port of
    `rust/crates/lakehouse-store/src/ingest_spec.rs`'s hostname-shape
    rule, imported from `adapters.sql` rather than re-implemented here --
    ONE canonical hostname-shape rule for this whole workstream) runs
    BEFORE `resolve_checked` for every advertised host: an advertised
    address is server-supplied text, and this module's own
    `dial.bootstrapServers` entries already pass the SAME check at
    `Dial::parse` time (`ingest_spec.rs`) -- an advertised host that is
    not even hostname-shaped (e.g. carries `;`) is refused here for the
    identical reason, before a DNS lookup is even attempted."""
    for host, _port in metadata.brokers:
        _validate_hostname("advertised broker host", host)
    return [resolve_checked(host, port) for host, port in metadata.brokers]
