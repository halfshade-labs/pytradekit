"""The two spellings must not create separate Python classes or module state."""

import importlib
import pickle
import sys

import pytest


def test_shared_types_and_pickle():
    from cctradekit.utils.custom_types import InstCode
    from cctradekit.utils.dynamic_types import ExchangeId
    from pytradekit.utils.custom_types import InstCode as LegacyInstCode
    from pytradekit.utils.dynamic_types import ExchangeId as LegacyExchangeId

    assert InstCode is LegacyInstCode
    assert ExchangeId is LegacyExchangeId
    assert pickle.loads(pickle.dumps(LegacyInstCode)) is InstCode


@pytest.mark.parametrize("suffix", [
    "utils", "utils.time_handler", "utils.exceptions", "restful", "ws",
    "gateway.websocket", "trading_setup.inst_code_usage",
])
def test_modules_keep_legacy_identity(suffix):
    current = importlib.import_module("cctradekit." + suffix)
    legacy = importlib.import_module("pytradekit." + suffix)
    assert current is legacy
    assert current.__spec__.name == "pytradekit." + suffix


def test_unknown_modules_and_reload():
    import cctradekit

    original = list(sys.meta_path)
    importlib.reload(cctradekit)
    assert sys.meta_path == original
    with pytest.raises(ModuleNotFoundError):
        importlib.import_module("cctradekit.utils.no_such_module")
