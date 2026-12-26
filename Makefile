.PHONY: install
install:
	cargo build --locked --release --bin soryu --target-dir target
	@mkdir -p "$$HOME/.local/bin"
	@test "$$HOME/.local/bin/soryu" -ef bin/soryu || ln -s "$$PWD/bin/soryu" "$$HOME/.local/bin/"
	@test "$$(command -v soryu)" -ef bin/soryu || { echo 'PATH の先頭に $$HOME/.local/bin を追加してください。' >&2; exit 1; }
	@soryu --version
