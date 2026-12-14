"""Company profiles (display only): cache freshness, ticker check, a failed refresh never loses the old profile."""
from datetime import date, timedelta

import pytest

from src import company


@pytest.fixture
def folder(tmp_path, monkeypatch):
    monkeypatch.setattr(company, "FOLDER", tmp_path)
    return tmp_path


def test_fresh_is_30_days():
    assert company.fresh({"fetched": date.today().isoformat() + "T10:00:00"})
    assert not company.fresh({"fetched": (date.today() - timedelta(days=31)).isoformat()})
    assert not company.fresh({}) and not company.fresh(None)


def test_rejects_anything_but_a_ticker(folder):
    for bad in ["../.env", "a/b", "", "x" * 21]:
        with pytest.raises(ValueError):
            company.get(bad, s={})


def test_fresh_cache_is_served_without_a_request(folder, monkeypatch):
    company.save({"ticker": "AAA", "name": "A Corp", "fetched": date.today().isoformat()})
    monkeypatch.setattr(company, "fetch", lambda k, y: pytest.fail("fetched although the cache is fresh"))
    assert company.get("AAA", s={})["name"] == "A Corp"


def test_old_cache_is_refreshed_with_the_yahoo_symbol(folder, monkeypatch):
    company.save({"ticker": "SAN", "name": "old", "fetched": "2020-01-01"})
    seen = []
    monkeypatch.setattr(company, "fetch", lambda k, y: seen.append(y) or {"ticker": k, "name": "new", "fetched": date.today().isoformat()})
    assert company.get("SAN", s={"universe": {"SAN": {"yahoo": "SAN.PA"}}})["name"] == "new"
    assert seen == ["SAN.PA"] and company.cached("SAN")["name"] == "new"


def test_a_failed_refresh_keeps_the_old_profile(folder, monkeypatch):
    company.save({"ticker": "BBB", "name": "kept", "fetched": "2020-01-01"})
    monkeypatch.setattr(company, "fetch", lambda k, y: (_ for _ in ()).throw(RuntimeError("Yahoo down")))
    assert company.main(["BBB"]) == 1
    assert company.cached("BBB")["name"] == "kept"
