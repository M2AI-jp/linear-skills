"""Linux で同じ入力に対する実時間・最大 RSS の中央値を比較する。"""
import argparse
from contextlib import ExitStack
from pathlib import Path
from statistics import median
import subprocess
import sys
from tempfile import TemporaryDirectory

from parity import PYTHON, RUST, Scenario


# Python から直接 wait4 すると、exec 前の計測側 Python の RSS が下限になる。
# 小さな親から起動し、計測器のコンパイルと起動は計測時間から外す。
PROBE = r"""
#include <stdio.h>
#include <sys/wait.h>
#include <sys/resource.h>
#include <time.h>
#include <unistd.h>

int main(int argc, char **argv) {
    struct timespec start, end;
    struct rusage usage;
    int status;
    if (argc < 2 || clock_gettime(CLOCK_MONOTONIC, &start)) return 1;
    pid_t pid = fork();
    if (pid == 0) {
        if (!freopen("/dev/null", "w", stdout)) _exit(126);
        execv(argv[1], argv+1);
        _exit(127);
    }
    if (pid < 0 || wait4(pid, &status, 0, &usage) != pid || status) return 1;
    if (clock_gettime(CLOCK_MONOTONIC, &end)) return 1;
    double ms = (end.tv_sec-start.tv_sec)*1e3 + (end.tv_nsec-start.tv_nsec)/1e6;
    printf("%.6f %.6f\n", ms, usage.ru_maxrss/1024.);
    return 0;
}
"""


def measure(probe, world, args):
    data = subprocess.check_output([probe, world.binary, *args], cwd=world.root, env=world.env,
                                   stdin=subprocess.DEVNULL, text=True, timeout=30)
    return tuple(map(float, data.split()))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("-n", type=int, default=15)
    n = parser.parse_args().n
    if n < 1 or not sys.platform.startswith("linux"):
        parser.error("Linux と正の測定回数が必要です")
    with ExitStack() as cleanup:
        probe = Path(cleanup.enter_context(TemporaryDirectory())) / "probe"
        subprocess.run(["cc", "-x", "c", "-O2", "-o", probe, "-"], input=PROBE, text=True, check=True)
        worlds = []
        for binary in [PYTHON, RUST]:
            world = Scenario()
            cleanup.callback(world.close)
            world.install(binary)
            world.one()
            world.write("app/main.txt", "v2\n")
            world.commit("変更")
            worlds.append(world)

        print("command,python_ms,rust_ms,python_MiB,rust_MiB,speedup", flush=True)
        for command in ["", "accept", "status --fresh", "status", "check", "gate"]:
            for world in worlds:
                world.run(command)  # 予熱と、出力・終了コードの確認
            if worlds[0].outputs[-1] != worlds[1].outputs[-1]:
                raise AssertionError(f"{command} の比較条件が違います")
            samples = [[], []]
            for i in range(n):
                for index in [i % 2, 1 - i % 2]:
                    samples[index].append(measure(probe, worlds[index], command.split()))
            (pt, pm), (rt, rm) = [map(median, zip(*rows)) for rows in samples]
            print(f"{command or 'help'},{pt:.2f},{rt:.2f},{pm:.2f},{rm:.2f},{pt / rt:.2f}", flush=True)


if __name__ == "__main__":
    main()
