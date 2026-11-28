#!/usr/bin/env python3
"""Compare release input latency on one dictionary and isolated IBus sessions."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import tempfile

from ibus_perf import run as ibus_run
from input_perf import metrics


def personal_history():
    """A nearly full synthetic journal without any user's data."""
    rows = []
    for i in range(3990):
        suffix = ''.join(chr(97 + digit) for digit in (i // 676, i // 26 % 26, i % 26))
        rows.append(f"U\t1\tya'{suffix}\t测\t5\t0\n")
    return ''.join(rows).encode()


def medians(samples):
    return {
        name: {
            metric: statistics.median(row[name][metric] for row in samples)
            for metric in values
        }
        for name, values in samples[0].items()
    }


def sha(path):
    with path.open('rb') as file:
        return hashlib.file_digest(file, 'sha256').hexdigest()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--before', type=Path, required=True, help='directory of release executables')
    parser.add_argument('--after', type=Path, required=True, help='directory of release executables')
    parser.add_argument('--image', type=Path, required=True)
    parser.add_argument('--output', type=Path, required=True)
    parser.add_argument('--runs', type=int, default=3)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error('--runs must be positive')

    image = args.image.resolve()
    binaries = {'before': args.before.resolve(), 'after': args.after.resolve()}
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    samples = {version: {} for version in binaries}
    seed = personal_history()

    def save(version, workload, index, text):
        (output / f'{version}-{workload}-{index + 1}.txt').write_text(text)
        samples[version].setdefault(workload, []).append(metrics(text))
        print(f'{version} {workload}: {index + 1}/{args.runs}', flush=True)

    with tempfile.TemporaryDirectory(prefix='waypinyin-paired-') as tmp:
        env = dict(os.environ, XDG_CONFIG_HOME=tmp + '/config', XDG_DATA_HOME=tmp + '/data',
                   WAYPINYIN_LEXICON=str(image), WAYPINYIN_MODEL=str(image.with_suffix('.lm')))
        # Keep native probes and both daemon routes on precisely the same model.
        old_model = os.environ.pop('WAYPINYIN_MODEL', None)
        try:
            for index in range(args.runs):
                versions = list(binaries) if index % 2 == 0 else list(reversed(binaries))
                for version in versions:
                    path = binaries[version]
                    for name, probe, flags in [
                        ('core', 'input_latency', ['bench']),
                        ('context', 'context_latency', []),
                        ('stress', 'stress_latency', []),
                    ]:
                        result = subprocess.check_output(
                            [str(path / probe), *flags], env=env, text=True, timeout=180,
                        )
                        save(version, name, index, result)
                    for name, journal in [('ibus', None), ('ibus_history', seed)]:
                        result, _ = ibus_run(
                            path / 'waypinyin', binaries['before'] / 'ibus_latency', image,
                            'bench', routed=True, journal_seed=journal,
                        )
                        save(version, name, index, result)
        finally:
            if old_model is not None:
                os.environ['WAYPINYIN_MODEL'] = old_model

    model = image.with_suffix('.lm')
    report = {
        'runs': args.runs,
        'dictionary_sha256': sha(image),
        'model_sha256': sha(model) if model.exists() else None,
        'engine_sha256': {version: sha(path / 'waypinyin') for version, path in binaries.items()},
        'synthetic_journal_rows': 3990,
        'samples': samples,
        'median': {version: {name: medians(rows) for name, rows in workloads.items()}
                   for version, workloads in samples.items()},
    }
    (output / 'comparison.json').write_text(json.dumps(report, indent=2) + '\n')


if __name__ == '__main__':
    main()
