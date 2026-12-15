# Translating UFlinux

English source text is the fallback. Maintain UTF-8 PO catalogs alongside the
application. Use GNU gettext with Rust support for extraction.

Run these commands from a catalog directory in this repository. The available
directories are po.

    make pot
    # For a new language, replace fr with its locale code.
    msginit --locale=fr --input="$(ls *.pot)" --output-file=fr.po
    # After source changes, merge existing work and review fuzzy entries.
    make update
    make check
    make install DESTDIR="$(mktemp -d)"

Edit msgstr fields, preserving placeholders, command options, keyboard
mnemonics and trailing semicolons in desktop keywords. Keep all plural forms
required by the language. Czech uses three forms (1, 2–4, other). The build
checks all catalogs and requires a complete Czech translation of the template.
Commit the PO and POT files. Compiled MO files belong in the package.

For native Rust apps, start a new process with the desired session locale.
Compile with LOCALEDIR pointing at the staged usr/share/locale directory to
test locally. Translate complete user-facing messages at the display boundary.
Use literal tr calls in Rust and mark for strings looked up later. Keep action
ids, D-Bus payloads and machine output stable.

Before releasing these translations, run `make check-complete` or run the
Localization workflow with `require_complete` enabled. Record fluent review of
deletion and authentication text for each locale against the release revision,
including confirmations and polkit prompts.
