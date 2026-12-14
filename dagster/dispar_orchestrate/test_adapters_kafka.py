"""Unit tests for `dagster/dispar_orchestrate/adapters/kafka.py`.

No real network: `KafkaConsumer` is never constructed -- every test drives
a fake consumer exposing only the surface `consume_one_batch` uses
(`_client.cluster.brokers()`, `.poll(...)`), matching
`test_adapters_mongodb.py`'s fake-driver style. `resolve_checked`/
`checking_resolver` are injected, never the real network-touching
defaults, so `SsrfBlocked` behaviour is exercised with no DNS/socket call.

Run with:
~/.cache/rantai-dagster-venv/bin/python -m pytest dagster/dispar_orchestrate/test_adapters_kafka.py -q
"""

from __future__ import annotations

import contextlib

import pytest

from dispar_orchestrate.adapters.kafka import BatchResult, consume_one_batch
from dispar_orchestrate.ssrf_guard import ResolvedAddress, SsrfBlocked


class _FakeBroker:
    def __init__(self, host, port):
        self.host, self.port = host, port


class _FakeCluster:
    def __init__(self, brokers):
        self._brokers = brokers

    def brokers(self):
        return self._brokers


class _FakeClient:
    def __init__(self, brokers):
        self.cluster = _FakeCluster(brokers)


class _FakeRecord:
    def __init__(self, value, partition, offset):
        self.value, self.partition, self.offset = value, partition, offset


class _FakeConsumer:
    """Mirrors kafka-python's `KafkaConsumer` surface this module uses:
    `_client.cluster.brokers()` (metadata pre-check), `.poll(...)`
    (returns `{TopicPartition: [records]}`, kafka-python's real shape --
    not one record at a time), `.commit(...)`."""

    def __init__(self, brokers, batches):
        self._client = _FakeClient(brokers)
        self._batches = list(batches)  # list of {TopicPartition: [record, ...]}

    def poll(self, timeout_ms=1000, max_records=500):
        return self._batches.pop(0) if self._batches else {}

    def close(self):
        pass


def test_consume_one_batch_refuses_if_any_advertised_broker_is_internal():
    consumer = _FakeConsumer(brokers=[_FakeBroker("internal.invalid", 9092)], batches=[])

    def _resolve(host, port):
        raise SsrfBlocked("refused")

    with pytest.raises(SsrfBlocked):
        consume_one_batch(consumer, topic="orders", max_seconds=1, resolve_checked=_resolve)


def test_consume_one_batch_returns_messages_and_max_offset_per_partition():
    from kafka import TopicPartition

    tp = TopicPartition("orders", 0)
    consumer = _FakeConsumer(
        brokers=[_FakeBroker("broker-a.invalid", 9092)],
        batches=[{tp: [_FakeRecord(b'{"id":1}', 0, 10), _FakeRecord(b'{"id":2}', 0, 11)]}],
    )
    result = consume_one_batch(
        consumer,
        topic="orders",
        max_seconds=1,
        resolve_checked=lambda h, p: ResolvedAddress(ip="93.184.216.34", port=p, family=2),
        checking_resolver=lambda **_: contextlib.nullcontext(),
    )
    assert isinstance(result, BatchResult)
    assert [r["id"] for r in result.rows] == [1, 2]
    assert result.offsets_to_commit == {0: 11}  # last offset seen, not count


def test_consume_one_batch_wraps_the_whole_poll_loop_in_checking_resolver():
    # Not just a pre-check -- the WHOLE batch (pre-check and every
    # poll iteration) runs inside checking_resolver, so a broker
    # re-advertised and reconnected to MID-BATCH is still checked.
    entered = []

    class _FakeCtx:
        def __enter__(self):
            entered.append(True)

        def __exit__(self, *a):
            return False

    consumer = _FakeConsumer(brokers=[_FakeBroker("broker-a.invalid", 9092)], batches=[])
    consume_one_batch(
        consumer,
        topic="orders",
        max_seconds=0,
        resolve_checked=lambda h, p: ResolvedAddress(ip="93.184.216.34", port=p, family=2),
        checking_resolver=lambda **_: _FakeCtx(),
    )
    assert entered == [True]


def test_consume_one_batch_never_advances_the_offset_before_the_caller_confirms_the_write():
    # The offset commit itself is the CALLER's job (ingest_factory.py's
    # run_kafka_stream_batch) -- consume_one_batch itself never writes to
    # bronze_meta.ingest_offset or calls consumer.commit, only RETURNS
    # what the caller should commit once the sink write succeeds. Proven
    # by absence: no import of bronze_catalog here, and no `.commit(`
    # call anywhere in the module's own source.
    import inspect

    import dispar_orchestrate.adapters.kafka as kafka_mod

    source = inspect.getsource(kafka_mod)
    assert "bronze_catalog" not in source
    assert ".commit(" not in source


def test_offset_and_metadata_is_built_with_one_positional_arg_not_a_none_metadata():
    # Verified executably rather than only in a doc
    # comment: kafka-python 3.0.11's OffsetAndMetadata field list/defaults
    # changed after 2.0 -- a `leader_epoch` field was added and `metadata`
    # defaults to `''`, not `None`.
    from kafka.structs import OffsetAndMetadata

    built = OffsetAndMetadata(6)
    assert built.offset == 6
    assert built.metadata == ""  # the real default (kafka/structs.py), never None
    assert built.leader_epoch == -1


def test_consume_refuses_when_the_advertised_broker_list_cannot_be_read():
    """An upgrade that moves kafka-python's internal cluster accessor must
    stop the batch with a named refusal, not a bare AttributeError from
    inside the poll loop: a broker list we cannot read is a broker set we
    cannot check, which is the whole point of the pre-check."""
    from dispar_orchestrate.adapters import kafka as kafka_adapter

    class _ConsumerWithoutClient:
        def poll(self, **_kwargs):  # pragma: no cover - never reached
            raise AssertionError("the batch must not start")

    with pytest.raises(kafka_adapter.BrokerListUnavailable):
        kafka_adapter.consume_one_batch(
            _ConsumerWithoutClient(), topic="orders", max_seconds=1
        )


def test_consume_refuses_a_batch_whose_first_message_carries_a_nested_value():
    """R7: a Kafka message carries no declared column types, so the batch's
    first decoded record is the sample the gate inspects. A nested JSON
    array/object is refused BEFORE the batch is written — and because the
    offset is only committed after a successful sink write, refusing here
    also means the batch is re-delivered rather than skipped."""
    from kafka import TopicPartition

    from dispar_orchestrate import column_gate

    tp = TopicPartition("orders", 0)
    consumer = _FakeConsumer(
        brokers=[_FakeBroker("broker-a.invalid", 9092)],
        batches=[{tp: [_FakeRecord(b'{"id":1,"lines":[{"sku":"x"}]}', 0, 10)]}],
    )
    with pytest.raises(column_gate.UnsupportedColumnType, match="lines"):
        consume_one_batch(
            consumer,
            topic="orders",
            max_seconds=1,
            resolve_checked=lambda h, p: ResolvedAddress(ip="93.184.216.34", port=p, family=2),
            checking_resolver=lambda **_: contextlib.nullcontext(),
        )



def test_the_topic_id_is_the_brokers_or_empty_when_it_gives_none() -> None:
    # SRC-58: read through kafka-python's private cluster metadata, and "" (which matches any
    # stored ID) when the broker has no topic IDs or the library changed shape.
    import types

    from dispar_orchestrate.adapters.kafka import topic_id

    def consumer_with(value):
        cluster = types.SimpleNamespace(topic_id=lambda _t: value)
        return types.SimpleNamespace(_client=types.SimpleNamespace(cluster=cluster))

    assert topic_id(consumer_with("abc-123"), "orders") == "abc-123"
    assert topic_id(consumer_with(None), "orders") == ""
    assert topic_id(types.SimpleNamespace(), "orders") == ""
