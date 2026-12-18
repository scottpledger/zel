"""A test of the native py_test rule."""
import unittest

from examples.py_native.lib import GetNumber
from fib import Fib


class TestGetNumber(unittest.TestCase):

  def test_ok(self):
    self.assertEqual(GetNumber(), 42)

  def test_fib(self):
    self.assertEqual(Fib(5), 8)


if __name__ == '__main__':
  unittest.main()
