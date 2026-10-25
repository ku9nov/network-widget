.PHONY: build build-arm build-intel publish publish-arm publish-intel version

PROFILE = $(if $(DEBUG),debug,release)
ENV_FILE ?= .env

build: build-arm build-intel

build-arm publish-arm: TARGET = aarch64-apple-darwin
build-intel publish-intel: TARGET = x86_64-apple-darwin
publish-arm: ARCH = aarch64
publish-intel: ARCH = amd64

build-arm build-intel:
	set -a; [ ! -f $(ENV_FILE) ] || . $(abspath $(ENV_FILE)); set +a; \
	pnpm tauri build --target $(TARGET) --bundles app,dmg $(if $(DEBUG),--debug) \
		$${TAURI_SIGNING_PRIVATE_KEY:+--config '{"bundle":{"createUpdaterArtifacts":true}}'} && \
	if [ -n "$$FAYNOSYNC_TOKEN" ] && grep -qF -- "$$FAYNOSYNC_TOKEN" src-tauri/target/$(TARGET)/$(PROFILE)/netwidget; then \
		echo "FAYNOSYNC_TOKEN found in the built binary"; exit 1; \
	fi && \
	if [ -n "$$APPLE_ID" ]; then \
		dmg=$$(ls -t src-tauri/target/$(TARGET)/$(PROFILE)/bundle/dmg/*.dmg | head -1) && \
		xcrun notarytool submit "$$dmg" --apple-id "$$APPLE_ID" --password "$$APPLE_PASSWORD" --team-id "$$APPLE_TEAM_ID" --wait && \
		xcrun stapler staple "$$dmg"; \
	fi

publish: publish-arm publish-intel

publish-arm: build-arm
publish-intel: build-intel
publish-arm publish-intel:
	set -a; [ ! -f $(ENV_FILE) ] || . $(abspath $(ENV_FILE)); set +a; \
	scripts/publish.sh $(TARGET) $(ARCH) $(PROFILE)

version:
	@echo "$(V)" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$$' || { echo "usage: make version V=X.Y.Z"; exit 1; }
	sed -i '' -E 's/^(  "version": )"[^"]*"/\1"$(V)"/' package.json src-tauri/tauri.conf.json
	sed -i '' -E '1,/^version = /s/^version = "[^"]*"/version = "$(V)"/' src-tauri/Cargo.toml
	cargo update -p netwidget --offline --manifest-path src-tauri/Cargo.toml
