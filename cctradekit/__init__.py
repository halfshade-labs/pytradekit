"""CCTradeKit's public namespace, sharing the legacy implementation during migration."""

from importlib import import_module
from importlib.abc import Loader, MetaPathFinder
from importlib.util import find_spec, spec_from_loader
import sys


class _AliasLoader(Loader):
    """Return the original module without mutating its spec or duplicating state."""

    def __init__(self, target: str):
        self.target = target

    def exec_module(self, module):
        sys.modules[module.__name__] = import_module(self.target)

    def get_code(self, fullname):
        # Support python -m cctradekit.<module> for existing command-line tools.
        return find_spec(self.target).loader.get_code(self.target)


class _AliasFinder(MetaPathFinder):
    def find_spec(self, fullname, path=None, target=None):
        if not fullname.startswith("cctradekit."):
            return None
        original = "pytradekit" + fullname[len("cctradekit"):]
        spec = find_spec(original)
        if spec is None:
            return None
        return spec_from_loader(
            fullname, _AliasLoader(original),
            is_package=spec.submodule_search_locations is not None,
        )


# A plain __path__ alias would execute each module twice and split enum identities.
if "_alias_finder" not in globals():
    _alias_finder = _AliasFinder()
    sys.meta_path.insert(0, _alias_finder)
