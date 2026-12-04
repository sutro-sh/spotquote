SHELL := /bin/bash
IMAGE ?= spotquote:local

.PHONY: ci image
ci:
	.github/monorepo-ci.sh
image:
	docker build --platform linux/amd64 -t $(IMAGE) .
