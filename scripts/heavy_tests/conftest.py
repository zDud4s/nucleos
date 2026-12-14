"""The code under test is this checkout's broker, never the machine's staged one: without this,
a test that runs scripts/heavy.py without NUCLEOS_HEAVY_DIR would forward to master's copy."""

import os

os.environ["NUCLEOS_HEAVY_LOCAL"] = "1"
# The dev-anomalies trigger would otherwise spawn a detached tick from every broker run a test
# makes; its own tests clear this switch themselves.
os.environ["NUCLEOS_DEV_ANOMALIES"] = "0"
