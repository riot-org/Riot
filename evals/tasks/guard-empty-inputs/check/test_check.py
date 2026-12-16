import unittest

import metrics

FUNCS = ["mean", "median", "spread", "variance", "first_last", "top"]


class T(unittest.TestCase):
    def test_empty_raises(self):
        for name in FUNCS:
            with self.subTest(name):
                with self.assertRaises(ValueError) as cm:
                    getattr(metrics, name)([])
                self.assertEqual(str(cm.exception), "empty input")

    def test_normal_unchanged(self):
        v = [3, 1, 4, 1, 5]
        self.assertEqual(metrics.mean(v), 2.8)
        self.assertEqual(metrics.median(v), 3)
        self.assertEqual(metrics.median([1, 2, 3, 4]), 2.5)
        self.assertEqual(metrics.spread(v), 4)
        self.assertAlmostEqual(metrics.variance(v), 2.56)
        self.assertEqual(metrics.first_last(v), (3, 5))
        self.assertEqual(metrics.top(v), [5, 4, 3])
        self.assertEqual(metrics.top(v, 1), [5])


if __name__ == "__main__":
    unittest.main()
