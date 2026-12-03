import importlib.util
from pathlib import Path
import tempfile
import unittest

spec = importlib.util.spec_from_file_location('release', Path(__file__).resolve().parents[1] / 'scripts/release-expansion.py')
release = importlib.util.module_from_spec(spec)
spec.loader.exec_module(release)


class PlanSocketMount(unittest.TestCase):
    def test_resolver_socket_is_expected_only_while_plans_are_on(self):
        with tempfile.TemporaryDirectory() as folder:
            release.ROOT = Path(folder) / 'root'
            release.PLANS_DROPIN = Path(folder) / '50-plans.conf'
            (release.ROOT / 'data').mkdir(parents=True)
            data = {'/app/data': (str(release.ROOT / 'data'), True)}
            self.assertEqual(release.expected_binds(), data)

            (release.ROOT / 'covers').mkdir()
            covers = {**data, '/app/covers': (str(release.ROOT / 'covers'), False)}
            self.assertEqual(release.expected_binds(), covers)

            release.PLANS_DROPIN.write_text('[Service]\n')
            socket = '/run/vozen-music-entitlement'
            self.assertEqual(release.expected_binds(), {**covers, socket: (socket, False)})


if __name__ == '__main__':
    unittest.main()
