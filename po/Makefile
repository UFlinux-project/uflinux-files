DOMAIN = uflinux-files
LOCALEDIR ?= /usr/share/locale
POS := $(sort $(wildcard *.po))
.PHONY: pot update check check-complete install $(DOMAIN).pot
pot: $(DOMAIN).pot
$(DOMAIN).pot:
	xgettext --from-code=UTF-8 --package-name=$(DOMAIN) --add-comments=Translators: --no-location -L Rust -ktr -kmark -ktranslate -ktrn:1,2 -kdngettext:2,3 -ktrc:1c,2 -kask:2 -kask_checked:2 -kask_checked_with_row:2 -kbutton:1 -krow:1 -kmenu_item:1 -ksubmenu:1 -o $@ $$(find ../crates/uflinux-files/src ../crates/ufm-menu/src -name "*.rs" | LC_ALL=C sort)
	xgettext --from-code=UTF-8 --package-name=$(DOMAIN) --add-comments=Translators: --no-location -j -L Desktop -o $@ ../data/org.uflinux.Files.desktop
	xgettext --its=its/metadata.its --from-code=UTF-8 --no-location -j -o $@ ../data/org.uflinux.files.mount.policy
	sed -i '/^"POT-Creation-Date:/d' $@
update: pot
	@set -e; for po in $(POS); do msgmerge -U --backup=none "$$po" $(DOMAIN).pot; done
check:
	@set -e; while read -r locale; do \
	  case "$$locale" in \#*|"") continue;; esac; test -f "$$locale.po"; \
	done < GNOME-LINGUAS
	@set -e; for po in $(POS); do msgfmt --check -o /dev/null "$$po"; done
	@msgcmp cs.po $(DOMAIN).pot
check-complete:
	@set -eu; stage=$$(mktemp -d); trap 'rm -rf "$$stage"' EXIT; \
	$(MAKE) install DESTDIR="$$stage"; \
	sh check-coverage.sh "$$stage$(LOCALEDIR)" $(DOMAIN)
install: check
	@set -e; for po in $(POS); do \
	  dir="$(DESTDIR)$(LOCALEDIR)/$${po%.po}/LC_MESSAGES"; \
	  mkdir -p "$$dir"; msgfmt "$$po" -o "$$dir/$(DOMAIN).mo"; \
	done

	@set -e; temp=$$(mktemp -d); trap 'rm -rf "$$temp"' EXIT; \
	for po in $(POS); do cp "$$po" "$$temp"; echo "$${po%.po}" >> "$$temp/LINGUAS"; done; \
	sed '/^[A-Za-z][A-Za-z]*\[/d' ../data/org.uflinux.Files.desktop > "$$temp/org.uflinux.Files.desktop"; \
	mkdir -p "$(DESTDIR)/usr/share/applications"; \
	msgfmt --desktop -d "$$temp" --template="$$temp/org.uflinux.Files.desktop" -o "$(DESTDIR)/usr/share/applications/org.uflinux.Files.desktop"

	@set -e; temp=$$(mktemp -d); trap 'rm -rf "$$temp"' EXIT; \
	for po in $(POS); do cp "$$po" "$$temp"; echo "$${po%.po}" >> "$$temp/LINGUAS"; done; \
	sed '/^[[:space:]]*<[^>]* xml:lang=/d' ../data/org.uflinux.files.mount.policy > "$$temp/org.uflinux.files.mount.policy"; \
	mkdir -p "$(DESTDIR)/usr/share/polkit-1/actions"; \
	GETTEXTDATADIRS="$(CURDIR)" msgfmt --xml -d "$$temp" --template="$$temp/org.uflinux.files.mount.policy" -o "$(DESTDIR)/usr/share/polkit-1/actions/org.uflinux.files.mount.policy"
