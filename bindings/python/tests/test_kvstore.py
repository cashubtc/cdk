"""Key-Value store operations exposed through the Python FFI bindings."""

import asyncio
import shutil

import pytest

import cdk


@pytest.fixture
def kv_db(tmp_path):
    backend = cdk.WalletDbBackend.SQLITE(path=str(tmp_path / "kv.db"))
    return cdk.create_wallet_db(backend)


async def test_kv_write_and_read(kv_db):
    test_data = b"Hello, KVStore!"
    await kv_db.kv_write("app", "config", "greeting", test_data)

    result = await kv_db.kv_read("app", "config", "greeting")
    assert result is not None
    assert bytes(result) == test_data


async def test_kv_read_nonexistent(kv_db):
    assert await kv_db.kv_read("nonexistent", "namespace", "key") is None


async def test_kv_overwrite(kv_db):
    await kv_db.kv_write("app", "data", "counter", b"1")
    await kv_db.kv_write("app", "data", "counter", b"42")

    result = await kv_db.kv_read("app", "data", "counter")
    assert result is not None
    assert bytes(result) == b"42"


async def test_kv_remove(kv_db):
    await kv_db.kv_write("app", "temp", "to_delete", b"delete me")
    assert await kv_db.kv_read("app", "temp", "to_delete") is not None

    await kv_db.kv_remove("app", "temp", "to_delete")
    assert await kv_db.kv_read("app", "temp", "to_delete") is None


async def test_kv_list_keys(kv_db):
    await kv_db.kv_write("myapp", "settings", "theme", b"dark")
    await kv_db.kv_write("myapp", "settings", "language", b"en")
    await kv_db.kv_write("myapp", "settings", "timezone", b"UTC")
    await kv_db.kv_write("myapp", "other", "unrelated", b"data")

    keys = await kv_db.kv_list("myapp", "settings")
    assert sorted(keys) == ["language", "theme", "timezone"]
    assert "unrelated" not in keys


async def test_kv_list_empty_namespace(kv_db):
    keys = await kv_db.kv_list("nonexistent", "namespace")
    assert keys == []


async def test_kv_namespace_isolation(kv_db):
    await kv_db.kv_write("app1", "config", "key", b"app1_value")
    await kv_db.kv_write("app2", "config", "key", b"app2_value")
    await kv_db.kv_write("app1", "other", "key", b"app1_other_value")

    assert bytes(await kv_db.kv_read("app1", "config", "key")) == b"app1_value"
    assert bytes(await kv_db.kv_read("app2", "config", "key")) == b"app2_value"
    assert bytes(await kv_db.kv_read("app1", "other", "key")) == b"app1_other_value"


async def test_kv_binary_data(kv_db):
    test_cases = [
        ("empty", b""),
        ("null_byte", b"\x00"),
        ("all_bytes", bytes(range(256))),
        ("utf8_special", "Hello World".encode("utf-8")),
        ("random_binary", bytes([0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE])),
    ]

    for name, data in test_cases:
        await kv_db.kv_write("binary", "test", name, data)

    for name, expected_data in test_cases:
        result = await kv_db.kv_read("binary", "test", name)
        assert result is not None
        assert bytes(result) == expected_data


async def test_kv_large_value(kv_db):
    large_data = bytes([i % 256 for i in range(1024 * 1024)])
    await kv_db.kv_write("large", "data", "megabyte", large_data)

    result = await kv_db.kv_read("large", "data", "megabyte")
    assert result is not None
    assert bytes(result) == large_data


async def test_kv_special_key_names(kv_db):
    special_keys = [
        "simple",
        "with-dashes",
        "with_underscores",
        "MixedCase",
        "numbers123",
        "unicode_",
        "empty_value",
    ]

    for index, key in enumerate(special_keys):
        await kv_db.kv_write("special", "keys", key, f"value_{index}".encode())

    keys = await kv_db.kv_list("special", "keys")
    assert len(keys) == len(special_keys)
    for key in special_keys:
        assert key in keys


async def test_kv_persistence_across_instances(tmp_path):
    db_path = str(tmp_path / "persist.db")

    db1 = cdk.create_wallet_db(cdk.WalletDbBackend.SQLITE(path=db_path))
    await db1.kv_write("persist", "test", "mykey", b"persistent_value")
    del db1
    await asyncio.sleep(0.1)

    db2 = cdk.create_wallet_db(cdk.WalletDbBackend.SQLITE(path=db_path))
    result = await db2.kv_read("persist", "test", "mykey")
    assert result is not None
    assert bytes(result) == b"persistent_value"


async def test_sqlite_close_before_backup(tmp_path):
    """Await close through generated bindings before copying the main file."""
    path = str(tmp_path / "wallet.sqlite")
    backup = str(tmp_path / "backup.sqlite")
    db = cdk.WalletSqliteDatabase(path)
    await db.kv_write("backup", "test", "key", b"committed")

    # Multiple callers may close the same shared pool without dropping handles.
    await asyncio.gather(db.close_database(), db.close_database())
    with pytest.raises(cdk.FfiError) as exc_info:
        await db.kv_read("backup", "test", "key")
    assert "closed" in str(exc_info.value).lower()

    shutil.copyfile(path, backup)
    reopened = cdk.WalletSqliteDatabase(backup)
    try:
        value = await reopened.kv_read("backup", "test", "key")
        assert bytes(value) == b"committed"
    finally:
        await reopened.close_database()


async def test_kv_in_memory_concurrent_access():
    """Concurrent FFI access to the single-connection in-memory SQLite pool."""
    db = cdk.create_wallet_db(cdk.WalletDbBackend.SQLITE(path=":memory:"))

    async def write_and_read(index):
        key = f"key_{index}"
        value = f"value_{index}".encode()
        await db.kv_write("memory", "concurrent", key, value)
        result = await db.kv_read("memory", "concurrent", key)
        assert result is not None
        assert bytes(result) == value

    await asyncio.wait_for(
        asyncio.gather(*(write_and_read(index) for index in range(64))),
        timeout=10.0,
    )

    keys = await db.kv_list("memory", "concurrent")
    assert len(keys) == 64
