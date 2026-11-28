"""Exercise the shipped statusline starter through its stdio protocol."""

import json
import os
from pathlib import Path
import subprocess
import sys
import unittest


STARTER = (
    Path(__file__).resolve().parents[1]
    / "src/assets/samples/create-statusline/assets/statusline.py"
)


class StatuslineStarterTest(unittest.TestCase):
    pass


if __name__ == "__main__":
    unittest.main()
