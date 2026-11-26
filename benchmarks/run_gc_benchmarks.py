#!/usr/bin/env python3
"""Deterministic End-to-End GC Benchmark & Profiling Runner for Nessa.

Runs all 6 dedicated GC benchmarks (`benchmarks/gc/gc_01..gc_06`) plus the two
allocation/closure regression cross-checks (`benchmarks/nessa/04_struct_binary_trees.ns`
and `benchmarks/nessa/08_closure_pipeline.ns`).

Features:
- Builds release `nessa` via `bash scripts/cargo.sh build --release -p nessa` (when
  `--build` is passed or the binary does not exist).
- Precompiles `.nsbc` at `-O3` (`nessa_nsbc_jit` mode by default) to isolate
  runtime + GC performance from frontend compilation time.
- Runs configurable warmup + timed iterations (default: 1 warmup + 5 timed runs),
  verifying strict deterministic `CHECKSUM:` agreement on every run.
- Collects `kernel_ms` (median/min/iqr), `wall_ms`, `user_ms`, `sys_ms`, peak
  `rss_mib` via POSIX `os.wait4` `ru_maxrss`, application-level `GC_COLLECTIONS`
  and `PAUSE_US_*` metrics, optional `perf stat` counters, and automatic
  `NESSA_GC_STATS_JSON` ingestion when supported by the binary.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import statistics
import subprocess
import tempfile
import time
from pathlib import Path
from typing import Any

BENCH_DIR = Path(__file__).resolve().parent
REPO_ROOT = BENCH_DIR.parent
GC_BENCH_DIR = BENCH_DIR / "gc"
NESSA_BENCH_DIR = BENCH_DIR / "nessa"

BENCHMARK_SPECS: list[tuple[str, Path]] = [
    ("gc_01_ephemeral_alloc", GC_BENCH_DIR / "gc_01_ephemeral_alloc.ns"),
    ("gc_02_generational_tree", GC_BENCH_DIR / "gc_02_generational_tree.ns"),
    ("gc_03_graph_mutation", GC_BENCH_DIR / "gc_03_graph_mutation.ns"),
    ("gc_04_multicore_alloc_stw", GC_BENCH_DIR / "gc_04_multicore_alloc_stw.ns"),
    ("gc_05_large_objects_external_rc", GC_BENCH_DIR / "gc_05_large_objects_external_rc.ns"),
    ("gc_06_deep_stack_continuations", GC_BENCH_DIR / "gc_06_deep_stack_continuations.ns"),
    ("04_struct_binary_trees", NESSA_BENCH_DIR / "04_struct_binary_trees.ns"),
    ("08_closure_pipeline", NESSA_BENCH_DIR / "08_closure_pipeline.ns"),
]


def default_nessa_bin() -> Path:
    cargo_target = os.environ.get("CARGO_TARGET_DIR")
    if cargo_target:
        p = Path(cargo_target)
        if not p.is_absolute():
            p = REPO_ROOT / p
        return p / "release" / "nessa"
    return REPO_ROOT / "target" / "release" / "nessa"


def build_release_nessa() -> None:
    cmd = ["bash", str(REPO_ROOT / "scripts" / "cargo.sh"), "build", "--release", "-p", "nessa"]
    print(f"[build] Running: {' '.join(cmd)}", flush=True)
    subprocess.run(cmd, cwd=REPO_ROOT, check=True)


def parse_env_overrides(items: list[str] | None) -> dict[str, str]:
    env: dict[str, str] = {}
    if not items:
        return env
    for item in items:
        if "=" not in item:
            raise SystemExit(f"Invalid --env entry (expected KEY=VAL): {item}")
        k, v = item.split("=", 1)
        env[k] = v
    return env


def run_once(
    cmd: list[str],
    base_env: dict[str, str],
    stats_dir: Path,
    run_tag: str,
) -> dict[str, Any]:
    stats_path = stats_dir / f"{run_tag}.gc_stats.json"
    if stats_path.exists():
        stats_path.unlink()

    merged_env = os.environ.copy()
    merged_env.update(base_env)
    merged_env["NESSA_GC_STATS_JSON"] = str(stats_path)

    with tempfile.TemporaryFile(mode="w+b") as out_f, tempfile.TemporaryFile(mode="w+b") as err_f:
        t0 = time.perf_counter_ns()
        proc = subprocess.Popen(cmd, stdout=out_f, stderr=err_f, env=merged_env)
        _, status, rusage = os.wait4(proc.pid, 0)
        wall_ms = (time.perf_counter_ns() - t0) / 1_000_000.0
        proc.returncode = os.waitstatus_to_exitcode(status)

        out_f.seek(0)
        err_f.seek(0)
        stdout = out_f.read().decode("utf-8", errors="replace")
        stderr = err_f.read().decode("utf-8", errors="replace")

    if proc.returncode != 0:
        raise RuntimeError(
            f"Benchmark failed (exit {proc.returncode}): {' '.join(cmd)}\n"
            f"stdout:\n{stdout}\nstderr:\n{stderr}"
        )

    kernel_ms: float | None = None
    checksum: str | None = None
    gc_collections: int | None = None
    probe_metrics: dict[str, float] = {}

    for raw_line in stdout.splitlines():
        line = raw_line.strip()
        if line.startswith("KERNEL_MS:"):
            kernel_ms = float(line.split(":", 1)[1].strip())
        elif line.startswith("CHECKSUM:"):
            checksum = line.split(":", 1)[1].strip()
        elif line.startswith("GC_COLLECTIONS:"):
            gc_collections = int(line.split(":", 1)[1].strip())
        elif line.startswith("PROBE_SAMPLES:"):
            probe_metrics["probe_samples"] = float(line.split(":", 1)[1].strip())
        elif line.startswith("PAUSE_US_P50:"):
            probe_metrics["pause_us_p50"] = float(line.split(":", 1)[1].strip())
        elif line.startswith("PAUSE_US_P95:"):
            probe_metrics["pause_us_p95"] = float(line.split(":", 1)[1].strip())
        elif line.startswith("PAUSE_US_P99:"):
            probe_metrics["pause_us_p99"] = float(line.split(":", 1)[1].strip())
        elif line.startswith("PAUSE_US_MAX:"):
            probe_metrics["pause_us_max"] = float(line.split(":", 1)[1].strip())

    if kernel_ms is None or checksum is None:
        raise RuntimeError(
            f"Missing KERNEL_MS or CHECKSUM in stdout of {' '.join(cmd)}:\n{stdout}\nstderr:\n{stderr}"
        )

    gc_stats: dict[str, Any] | None = None
    if stats_path.exists() and stats_path.stat().st_size > 0:
        try:
            gc_stats = json.loads(stats_path.read_text(encoding="utf-8"))
        except json.JSONDecodeError:
            gc_stats = None

    sample: dict[str, Any] = {
        "kernel_ms": kernel_ms,
        "wall_ms": wall_ms,
        "user_ms": rusage.ru_utime * 1000.0,
        "sys_ms": rusage.ru_stime * 1000.0,
        "rss_mib": rusage.ru_maxrss / 1024.0,
        "checksum": checksum,
    }
    if gc_collections is not None:
        sample["gc_collections"] = gc_collections
    if probe_metrics:
        sample["probe"] = probe_metrics
    if gc_stats is not None:
        sample["gc_stats"] = gc_stats
    return sample


def run_perf_stat(cmd: list[str], base_env: dict[str, str]) -> dict[str, float]:
    merged_env = os.environ.copy()
    merged_env.update(base_env)
    perf_cmd = [
        "perf",
        "stat",
        "-x,",
        "-e",
        "cpu-cycles:u,instructions:u,branches:u,branch-misses:u,cache-misses:u",
        "--",
        *cmd,
    ]
    proc = subprocess.run(
        perf_cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=merged_env,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return {}
    metrics: dict[str, float] = {}
    for line in proc.stderr.splitlines():
        parts = line.split(",")
        if len(parts) < 3:
            continue
        raw_val, _, event = parts[0].strip(), parts[1].strip(), parts[2].strip()
        if not raw_val or raw_val.startswith("<"):
            continue
        try:
            val = float(raw_val)
        except ValueError:
            continue
        if "cycles" in event:
            metrics["cycles"] = val
        elif "instructions" in event:
            metrics["instructions"] = val
        elif "branch-misses" in event:
            metrics["branch_misses"] = val
        elif "branches" in event:
            metrics["branches"] = val
        elif "cache-misses" in event:
            metrics["cache_misses"] = val
    if metrics.get("cycles", 0.0) > 0.0 and "instructions" in metrics:
        metrics["ipc"] = metrics["instructions"] / metrics["cycles"]
    if metrics.get("branches", 0.0) > 0.0 and "branch_misses" in metrics:
        metrics["branch_miss_pct"] = 100.0 * metrics["branch_misses"] / metrics["branches"]
    return metrics


def precompile_nsbc(nessa_bin: Path, specs: list[tuple[str, Path]], build_dir: Path) -> dict[str, Path]:
    nsbc_dir = build_dir / "nsbc"
    nsbc_dir.mkdir(parents=True, exist_ok=True)
    artifacts: dict[str, Path] = {}
    build_env = {**os.environ, "NESSA_NO_CACHE": "1"}
    for name, src_path in specs:
        dst_ns = nsbc_dir / f"{name}.ns"
        shutil.copy2(src_path, dst_ns)
        proc = subprocess.run(
            [str(nessa_bin), "build", "-O3", str(dst_ns)],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            env=build_env,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"Failed to compile {name} ({src_path}):\nstdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
            )
        artifacts[name] = nsbc_dir / f"{name}.nsbc"
    return artifacts


def build_command(nessa_bin: Path, mode: str, src_path: Path, nsbc_path: Path | None) -> list[str]:
    if mode == "nsbc_jit":
        assert nsbc_path is not None
        return [str(nessa_bin), "run", "--jit", "auto", str(nsbc_path)]
    if mode == "jit_O3":
        return [str(nessa_bin), "run", "-O3", "--jit", "auto", str(src_path)]
    if mode == "interp_O3":
        return [str(nessa_bin), "run", "-O3", "--jit", "off", str(src_path)]
    if mode == "default":
        return [str(nessa_bin), "run", str(src_path)]
    raise ValueError(f"Unsupported mode: {mode}")


def aggregate_gc_stats(samples: list[dict[str, Any]]) -> dict[str, Any] | None:
    stats_list = [s["gc_stats"] for s in samples if "gc_stats" in s]
    if not stats_list:
        return None
    # Select the sample whose kernel_ms is closest to median, plus median over top-level numeric keys.
    med_kernel = statistics.median(s["kernel_ms"] for s in samples)
    rep = min(
        (s for s in samples if "gc_stats" in s),
        key=lambda s: abs(s["kernel_ms"] - med_kernel),
    )["gc_stats"]
    summary: dict[str, Any] = {}
    for k, v in rep.items():
        if isinstance(v, (int, float)) and not isinstance(v, bool):
            vals = [st[k] for st in stats_list if isinstance(st.get(k), (int, float))]
            if vals:
                med = statistics.median(vals)
                summary[k] = int(round(med)) if isinstance(v, int) else round(med, 3)
            else:
                summary[k] = v
        else:
            summary[k] = v
    return summary


def main() -> None:
    parser = argparse.ArgumentParser(description="Run Nessa End-to-End GC Benchmark Suite.")
    parser.add_argument("--nessa-bin", type=Path, default=None)
    parser.add_argument("--build", action="store_true", help="Build release nessa via scripts/cargo.sh first.")
    parser.add_argument(
        "--mode",
        choices=["nsbc_jit", "jit_O3", "interp_O3", "default"],
        default="nsbc_jit",
    )
    parser.add_argument("--warmup", type=int, default=1)
    parser.add_argument("--runs", type=int, default=5)
    parser.add_argument("--scenarios", nargs="*", default=None)
    parser.add_argument("--gc-plan", type=str, default=None, help="Set NESSA_GC_PLAN (e.g. Immix, StickyImmix).")
    parser.add_argument("--heap-mb", type=int, default=None, help="Set NESSA_HEAP_SIZE_MB (fixed heap in MiB).")
    parser.add_argument("--heap-min-mb", type=int, default=None, help="Set NESSA_HEAP_MIN_MB (dynamic min heap in MiB).")
    parser.add_argument("--heap-max-mb", type=int, default=None, help="Set NESSA_HEAP_MAX_MB (dynamic max heap in MiB).")
    parser.add_argument("--gc-threads", type=int, default=None, help="Set NESSA_GC_THREADS.")
    parser.add_argument("--env", action="append", default=[], help="Extra KEY=VAL env overrides (repeatable).")
    parser.add_argument("--perf", action="store_true", help="Collect hardware counters via perf stat.")
    parser.add_argument("--output", type=Path, default=None, help="Write JSON report to this path.")
    args = parser.parse_args()

    nessa_bin = args.nessa_bin.resolve() if args.nessa_bin else default_nessa_bin().resolve()
    if args.build or not nessa_bin.exists():
        build_release_nessa()
    if not nessa_bin.exists():
        raise SystemExit(f"Nessa release binary not found: {nessa_bin}")

    selected_specs = BENCHMARK_SPECS
    if args.scenarios:
        want = set(args.scenarios)
        selected_specs = [spec for spec in BENCHMARK_SPECS if spec[0] in want]
        missing = want - {name for name, _ in selected_specs}
        if missing:
            raise SystemExit(f"Unknown scenario(s): {sorted(missing)}")

    run_env: dict[str, str] = {"NESSA_NO_CACHE": "1"}
    if args.gc_plan:
        run_env["NESSA_GC_PLAN"] = args.gc_plan
    if args.heap_mb is not None:
        run_env["NESSA_HEAP_SIZE_MB"] = str(args.heap_mb)
    if args.heap_min_mb is not None:
        run_env["NESSA_HEAP_MIN_MB"] = str(args.heap_min_mb)
    if args.heap_max_mb is not None:
        run_env["NESSA_HEAP_MAX_MB"] = str(args.heap_max_mb)
    if args.gc_threads is not None:
        run_env["NESSA_GC_THREADS"] = str(args.gc_threads)
    run_env.update(parse_env_overrides(args.env))

    git_rev = subprocess.run(
        ["git", "rev-parse", "--short", "HEAD"],
        cwd=REPO_ROOT,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        check=False,
    ).stdout.strip()

    report: dict[str, Any] = {
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
        "git_rev": git_rev,
        "nessa_bin": str(nessa_bin),
        "mode": args.mode,
        "warmup": args.warmup,
        "runs": args.runs,
        "env_overrides": {k: v for k, v in run_env.items() if k != "NESSA_NO_CACHE"},
        "benchmarks": {},
    }

    with tempfile.TemporaryDirectory(prefix="nessa_gc_bench_") as tmp_str:
        tmp_dir = Path(tmp_str)
        stats_dir = tmp_dir / "stats"
        stats_dir.mkdir(parents=True, exist_ok=True)

        nsbc_map: dict[str, Path] = {}
        if args.mode == "nsbc_jit":
            nsbc_map = precompile_nsbc(nessa_bin, selected_specs, tmp_dir)
            print(f"[setup] Precompiled {len(nsbc_map)} .nsbc archives at -O3 (binary={nessa_bin})", flush=True)

        print(
            f"\n{'Benchmark':34s} | {'Kernel(ms)':>10s} | {'Min(ms)':>9s} | "
            f"{'Wall(ms)':>9s} | {'RSS(MiB)':>8s} | {'GCs':>5s} | {'Checksum':>12s}",
            flush=True,
        )
        print("-" * 104, flush=True)

        for name, src_path in selected_specs:
            cmd = build_command(nessa_bin, args.mode, src_path, nsbc_map.get(name))

            expected_checksum: str | None = None
            for w in range(args.warmup):
                warm_sample = run_once(cmd, run_env, stats_dir, f"{name}_w{w}")
                if expected_checksum is None:
                    expected_checksum = warm_sample["checksum"]
                elif warm_sample["checksum"] != expected_checksum:
                    raise RuntimeError(
                        f"CHECKSUM MISMATCH during warmup of {name}: "
                        f"got {warm_sample['checksum']}, expected {expected_checksum}"
                    )

            samples: list[dict[str, Any]] = []
            for r in range(args.runs):
                s = run_once(cmd, run_env, stats_dir, f"{name}_r{r}")
                if expected_checksum is None:
                    expected_checksum = s["checksum"]
                elif s["checksum"] != expected_checksum:
                    raise RuntimeError(
                        f"CHECKSUM MISMATCH on run {r} of {name}: "
                        f"got {s['checksum']}, expected {expected_checksum}"
                    )
                samples.append(s)

            kernels = [s["kernel_ms"] for s in samples]
            med_kernel = statistics.median(kernels)
            min_kernel = min(kernels)
            max_kernel = max(kernels)
            med_wall = statistics.median(s["wall_ms"] for s in samples)
            med_user = statistics.median(s["user_ms"] for s in samples)
            med_sys = statistics.median(s["sys_ms"] for s in samples)
            med_rss = statistics.median(s["rss_mib"] for s in samples)

            entry: dict[str, Any] = {
                "kernel_ms": round(med_kernel, 3),
                "kernel_min_ms": round(min_kernel, 3),
                "kernel_max_ms": round(max_kernel, 3),
                "wall_ms": round(med_wall, 3),
                "user_ms": round(med_user, 3),
                "sys_ms": round(med_sys, 3),
                "rss_mib": round(med_rss, 2),
                "checksum": expected_checksum,
                "kernel_samples_ms": [round(x, 3) for x in kernels],
            }

            gc_colls = [s["gc_collections"] for s in samples if "gc_collections" in s]
            gc_display = "-"
            if gc_colls:
                med_gc = int(round(statistics.median(gc_colls)))
                entry["gc_collections"] = med_gc
                gc_display = str(med_gc)

            if all("probe" in s for s in samples):
                probe_keys = ["probe_samples", "pause_us_p50", "pause_us_p95", "pause_us_p99", "pause_us_max"]
                entry["probe"] = {
                    k: round(statistics.median(s["probe"][k] for s in samples if k in s["probe"]), 2)
                    for k in probe_keys
                    if any(k in s["probe"] for s in samples)
                }

            gc_stats_agg = aggregate_gc_stats(samples)
            if gc_stats_agg is not None:
                entry["gc_stats"] = gc_stats_agg

            if args.perf:
                entry["perf"] = run_perf_stat(cmd, run_env)

            report["benchmarks"][name] = entry

            extra = ""
            if "probe" in entry:
                p = entry["probe"]
                extra = (
                    f"  [probe us: p50={p.get('pause_us_p50', 0):.1f} "
                    f"p95={p.get('pause_us_p95', 0):.1f} "
                    f"p99={p.get('pause_us_p99', 0):.1f} "
                    f"max={p.get('pause_us_max', 0):.1f}]"
                )
            elif "gc_stats" in entry:
                gs = entry["gc_stats"]
                extra = f"  [gc_stats keys={len(gs)}]"

            print(
                f"{name:34s} | {med_kernel:10.3f} | {min_kernel:9.3f} | "
                f"{med_wall:9.3f} | {med_rss:8.2f} | {gc_display:>5s} | {str(expected_checksum):>12s}{extra}",
                flush=True,
            )

    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        print(f"\nSaved GC benchmark JSON report to {args.output}", flush=True)


if __name__ == "__main__":
    main()
