#!/bin/sh
set -eu
cd "$(dirname "$0")"
python -m pip uninstall -y pytradekit cctradekit
python -m pip install .
