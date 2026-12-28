#!/bin/sh
# Добавляет ClipboardManager в меню приложений текущего пользователя. Права администратора не нужны.
set -eu
cd "$(dirname "$0")"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
bin="$HOME/.local/bin"
icons="$data/icons/hicolor/256x256/apps"

mkdir -p "$bin" "$icons" "$data/applications"
rm -f "$bin/clipboard-manager" # запущенную программу нельзя перезаписать, но можно заменить
cp clipboard-manager "$bin/clipboard-manager"
chmod 755 "$bin/clipboard-manager"
cp clipboard-manager.png "$icons/clipboard-manager.png"
cat > "$data/applications/clipboard-manager.desktop" <<END
[Desktop Entry]
Type=Application
Name=ClipboardManager
Comment=История буфера обмена с поиском
Exec="$bin/clipboard-manager"
Icon=clipboard-manager
StartupWMClass=clipboard-manager
Categories=Utility;
END
echo "Готово: ClipboardManager появился в меню приложений."
