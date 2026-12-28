#!/bin/sh
# Упаковывает target/ClipboardManager.app в target/ClipboardManager-mac.dmg, где его перетаскивают в «Программы».
# Сначала запустите mac/build.sh. Нужны Python 3 и интернет: скачивается dmgbuild.
set -eu
cd "$(dirname "$0")/.."
python3 -m venv target/dmgbuild
target/dmgbuild/bin/pip install --quiet --disable-pip-version-check dmgbuild==2.0.0
rm -f target/ClipboardManager-mac.dmg
target/dmgbuild/bin/dmgbuild -s mac/dmg.py ClipboardManager target/ClipboardManager-mac.dmg
echo "Готово: target/ClipboardManager-mac.dmg"
