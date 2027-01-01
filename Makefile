.PHONY: help run dev test test-all lint fmt fmt-check build verify clean migrate proxy-check package-check
.PHONY: ansible-deps ansible-lint ansible-syntax ansible-check ansible-verify ansible-provision
.PHONY: ansible-agent ansible-join ansible-vpn-worker ansible-edge ansible-first-app ansible-vault-edit ansible-vault-view

CARGO ?= cargo
ANSIBLE_DIR ?= deploy/ansible

help: ## Show available targets
	@grep -E '^[a-zA-Z_-]+:.*?## .*$$' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-16s\033[0m %s\n", $$1, $$2}'

run: ## Run turaes locally (config/default.toml)
	$(CARGO) run -- serve

dev: ## Run with AUTH_DISABLED=1 and debug logging
	AUTH_DISABLED=1 RUST_LOG=debug TURAES_LOG=debug $(CARGO) run -- serve

migrate: ## Apply database migrations
	$(CARGO) run -- migrate

lint: ## Clippy, deny warnings
	$(CARGO) clippy --workspace --all-targets -- -D warnings

fmt: ## Format the workspace
	$(CARGO) fmt --all

fmt-check: ## Check formatting
	$(CARGO) fmt --all -- --check

test: ## Unit + doc tests
	$(CARGO) test --workspace

test-all: ## Unit + integration tests
	$(CARGO) test --workspace --all-targets

js-check: ## Syntax-check frontend ES modules
	sh scripts/check-js.sh

test-js: ## Frontend unit tests (node --test, zero-build)
	node --test tests/frontend/*.test.mjs

certs-check: ## Fixture test for TLS issuance automation (needs sqlite3, openssl)
	bash scripts/check-certs.sh

build: ## Release build
	$(CARGO) build --workspace --release

proxy-check: ## Type-check with the optional Pingora proxy enabled (Linux)
	$(CARGO) check -p turaes-proxy --features pingora

proxy-build: ## Release build with the Pingora proxy enabled (Linux)
	$(CARGO) build --release --features proxy

package-check: ## Build every crate from its crates.io package (publishes nothing)
	@# A fresh target directory: cargo would otherwise check against the crates
	@# it packaged last time under the same version.
	dir="$$(mktemp -d)"; trap 'rm -rf "$$dir"' EXIT; \
		CARGO_TARGET_DIR="$$dir" $(CARGO) package --workspace --locked

verify: lint fmt-check test-all js-check test-js certs-check ## The gate: lint + fmt + tests + frontend + certs

clean: ## Remove build artifacts
	$(CARGO) clean

# --- Ansible provisioning (deploy/ansible) --------------------------------

ansible-deps: ## Install ansible-core + collections (controller)
	python3 -m pip install -r $(ANSIBLE_DIR)/requirements.txt
	ansible-galaxy collection install -r $(ANSIBLE_DIR)/requirements.yml

ansible-lint: ## Lint the playbooks/roles
	cd $(ANSIBLE_DIR) && ansible-lint .

ansible-syntax: ## Syntax-check all playbooks (against the example inventory)
	cd $(ANSIBLE_DIR) && for pb in provision agent join edge vpn-worker; do ansible-playbook --syntax-check -i inventory/hosts.example.yml "playbooks/$$pb.yml"; done

ansible-check: ## Dry-run against the host (connects, changes nothing)
	cd $(ANSIBLE_DIR) && ansible-playbook --check playbooks/provision.yml

ansible-verify: ansible-lint ansible-syntax ansible-check ## Lint + syntax + dry-run (the gate)

ansible-provision: ## Provision the control plane end-to-end
	cd $(ANSIBLE_DIR) && ansible-playbook playbooks/provision.yml

ansible-agent: ## Prep worker nodes for the agent (SSH key + hardening)
	cd $(ANSIBLE_DIR) && ansible-playbook playbooks/agent.yml

ansible-join: ## Register + bootstrap workers from the control plane
	cd $(ANSIBLE_DIR) && ansible-playbook playbooks/join.yml

ansible-vpn-worker: ## Set up workers that join over WireGuard
	cd $(ANSIBLE_DIR) && ansible-playbook playbooks/vpn-worker.yml

ansible-edge: ## Provision edge nodes
	cd $(ANSIBLE_DIR) && ansible-playbook playbooks/edge.yml

ansible-first-app: ## Add + deploy the first app only
	cd $(ANSIBLE_DIR) && ansible-playbook playbooks/provision.yml --tags first-app

ansible-vault-edit: ## Edit the encrypted OAuth secrets
	ansible-vault edit $(ANSIBLE_DIR)/group_vars/vault.yml

ansible-vault-view: ## View the encrypted OAuth secrets
	ansible-vault view $(ANSIBLE_DIR)/group_vars/vault.yml
