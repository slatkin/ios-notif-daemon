PREFIX      ?= /usr/local
BINDIR       = $(PREFIX)/bin
USER_BINDIR ?= $(HOME)/.local/bin
SYSUNIT      = /etc/systemd/system
USRUNIT      = $(HOME)/.config/systemd/user
RUNAS   := $(shell whoami)

HOST        ?= slatkin@pve.local
REMOTE_BIN   = /usr/local/bin/iosd
SERVICE      = iosd

.PHONY: build dist install-daemon install-client install enable uninstall deploy

build:
	cargo build --release

dist: build
	mkdir -p dist
	strip -o dist/iosd target/release/iosd
	strip -o dist/ios-client target/release/ios-client
	cp iosd.service ios-client.service install.sh dist/
	chmod +x dist/install.sh
	@echo "dist/ ready — copy to server and run: ./install.sh"

install-daemon: build
	sudo install -Dm755 target/release/iosd $(BINDIR)/iosd
	sed 's/RUNAS/$(RUNAS)/' iosd.service \
		| sudo tee $(SYSUNIT)/iosd.service > /dev/null
	sudo chmod 644 $(SYSUNIT)/iosd.service
	sudo systemctl daemon-reload

install-client: build
	install -Dm755 target/release/ios-client $(USER_BINDIR)/ios-client
	mkdir -p $(USRUNIT)
	install -Dm644 ios-client.service $(USRUNIT)/ios-client.service
	systemctl --user daemon-reload

install: install-daemon install-client

enable:
	sudo systemctl enable --now iosd
	systemctl --user enable --now ios-client

deploy: build
	scp target/release/iosd $(HOST):/tmp/iosd.new
	ssh $(HOST) "sudo mv /tmp/iosd.new $(REMOTE_BIN) && sudo chmod 755 $(REMOTE_BIN)"
	ssh $(HOST) "sudo systemctl restart $(SERVICE)"
	@sleep 2
	ssh $(HOST) "systemctl is-active $(SERVICE) && systemctl status $(SERVICE) --no-pager -l"
	@echo "Deploy complete. Go eat your stew."

uninstall:
	-sudo systemctl disable --now iosd
	-systemctl --user disable --now ios-client
	sudo rm -f $(BINDIR)/iosd $(SYSUNIT)/iosd.service
	rm -f $(USER_BINDIR)/ios-client $(USRUNIT)/ios-client.service
	sudo systemctl daemon-reload
	systemctl --user daemon-reload
