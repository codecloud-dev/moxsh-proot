# mox-proot 内核能力探针：make 即编译并运行。
# 只用 cc，零外部依赖。JSON 走 stdout，人话报告走 stderr。
CC ?= cc
CFLAGS ?= -O2 -std=c11 -Wall -Wextra

.PHONY: all probe run clean

all: run

probe: probe.c
	$(CC) $(CFLAGS) -o $@ $<

run: probe
	./probe

clean:
	rm -f probe
