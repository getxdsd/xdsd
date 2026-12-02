-include ../.dev.env
-include ./.dev.env

export XDSD_BOOTSTRAP_EMAIL=admin@getxdsd.com
export XDSD_BOOTSTRAP_PASSWORD=xdsd@admin

.PHONY: help build dev test test-core test-store test-ctl test-migration

# run the control plane locally
dev:
	@echo 'run dev server...'
	@DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd REDIS_URL=redis://127.0.0.1:6379/0 cargo run -p xdsd-ctl -- --ui

# build the whole workspace
build:
	@echo 'start build...'
	@cargo build --workspace

# run all tests in order, stop on first failure
test: test-core test-store test-ctl test-migration
	@echo 'formatting...'
	@cargo fmt --all -q
	@echo '✅ All done!'

# xdsd-core: pure logic unit tests
test-core:
	@echo '==> xdsd-core'
	@cargo test -p xdsd-core

# xdsd-store: unit tests + PG / Redis integration tests
# 串行运行，避免测试用例并发占用 PostgreSQL、Redis 与进程 fd 配额
test-store:
	@echo '==> xdsd-store'
	@DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test REDIS_URL=redis://127.0.0.1:6379/1 cargo test -p xdsd-store -- --test-threads=1

# xdsd-ctl: redaction, summary, gRPC registry flow
test-ctl:
	@echo '==> xdsd-ctl'
	@DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test REDIS_URL=redis://127.0.0.1:6379/1 cargo test -p xdsd-ctl -- --test-threads=1

# migration: migration crate
test-migration:
	@echo '==> migration'
	@cargo test -p migration

# show help
help:
	@echo ''
	@echo 'Usage:'
	@echo ' make [target]'
	@echo ''
	@echo 'Targets:'
	@awk '/^[a-zA-Z\-\_0-9]+:/ { \
	helpMessage = match(lastLine, /^# (.*)/); \
		if (helpMessage) { \
			helpCommand = substr($$1, 0, index($$1, ":")-1); \
			helpMessage = substr(lastLine, RSTART + 2, RLENGTH); \
			printf "\033[36m%-22s\033[0m %s\n", helpCommand,helpMessage; \
		} \
	} \
	{ lastLine = $$0 }' $(MAKEFILE_LIST)

.DEFAULT_GOAL := help
