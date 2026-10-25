.PHONY: build build-arm build-intel version

build: build-arm build-intel

build-arm: TARGET = aarch64-apple-darwin
build-intel: TARGET = x86_64-apple-darwin
build-arm build-intel:
	set -a; [ ! -f .env ] || . ./.env; set +a; \
	pnpm tauri build --target $(TARGET) --bundles app,dmg && \
	if [ -n "$$APPLE_ID" ]; then \
		dmg=$$(ls -t src-tauri/target/$(TARGET)/release/bundle/dmg/*.dmg | head -1) && \
		xcrun notarytool submit "$$dmg" --apple-id "$$APPLE_ID" --password "$$APPLE_PASSWORD" --team-id "$$APPLE_TEAM_ID" --wait && \
		xcrun stapler staple "$$dmg"; \
	fi

version:
	@echo "$(V)" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$$' || { echo "usage: make version V=X.Y.Z"; exit 1; }
	sed -i '' -E 's/^(  "version": )"[^"]*"/\1"$(V)"/' package.json src-tauri/tauri.conf.json
	sed -i '' -E '1,/^version = /s/^version = "[^"]*"/version = "$(V)"/' src-tauri/Cargo.toml
	cargo update -p netwidget --offline --manifest-path src-tauri/Cargo.toml
