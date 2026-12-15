#!/bin/sh
set -eu

localedir=$1
domain=$2
temp=$(mktemp -d)
trap 'rm -rf "$temp"' EXIT

incomplete=
while IFS= read -r code; do
	case "$code" in '#'*|"") continue;; esac
	parent=
	# Match the display locale fallback used by the UFLinux desktop session.
	case "$code" in
		az_IR|be@latin|en@shaw|kk@latin|sr@latin|uz@cyrillic|zh_CN|zh_TW) ;;
		zh_HK) parent=zh_TW ;;
		ca@valencia|sr@ije) parent=${code%@*} ;;
		*_*) parent=${code%%_*} ;;
	esac
	msgunfmt --force-po "$localedir/$code/LC_MESSAGES/$domain.mo" -o "$temp/current.po"
	if [ -n "$parent" ] && [ -f "$localedir/$parent/LC_MESSAGES/$domain.mo" ]; then
		msgunfmt --force-po "$localedir/$parent/LC_MESSAGES/$domain.mo" -o "$temp/parent.po"
		msgcat --use-first "$temp/current.po" "$temp/parent.po" -o "$temp/combined.po"
	else
		cp "$temp/current.po" "$temp/combined.po"
	fi
	if ! msgcmp --no-fuzzy-matching "$temp/combined.po" "$domain.pot" 2>"$temp/errors"; then
		printf '%s: %s\n' "$code" "$(tail -n 1 "$temp/errors")" >&2
		incomplete=yes
	fi
done < GNOME-LINGUAS
[ -z "$incomplete" ]
