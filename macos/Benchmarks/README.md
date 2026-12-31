# Compare typing latency on macOS

Run this check after changing text shaping, glyph lookup, row invalidation or Metal submission.
It takes two trusted source trees on the same Mac. Each must have its own matching Release
archive from `./macos/build.sh`. Use a fresh output directory outside both trees.

```sh
python3 -B macos/Benchmarks/compare.py ../baseline/thurm . ../typing-results
python3 -B -m unittest discover -s macos/Benchmarks
```

The script stages the same XCTest fixture with each checkout and compiles both in Release
with testability enabled. The fixture uses the bundled JetBrains Mono with default features.
Turning on custom features can bypass the glyph lookup path this check exercises.

Each process types into a plain line at 120 × 36 cells and two styled prompts at 160 × 52.
One prompt ends in `$`, the other in `❯`. The first draw rebuilds the grid. Each later draw
must rebuild one row. The initial and final image digests must change within each run and
match across builds and launches for the same case.

The primary time runs from applying the synthetic frame until `draw` returns. The second
includes waiting for Metal to finish before reusing the offscreen image. The test does
that wait outside the primary timer. Neither number measures physical display latency.

## Read the results

Run with a quiet machine and the same power settings. Keep the output private because
compiler logs can include local paths. The runner uses 12 pairs of fresh processes. Each
ordering of the three workloads runs twice, once with each build first. Of 420 samples per
case, 20 warm up the process. The raw series in `results.json` retain every sample.
The first sample starts a case and may follow other workloads in the same process.

The table shows the median of each build’s per-launch p95 times and the median of the
12 changes within pairs, all in milliseconds. Positive changes mean the candidate took
longer. The two middle columns need not subtract to the paired change. The JSON file
also includes the first sample, warm p50, p99 and maximum, both timings for each sample,
the launch order, and hashes of the fixtures, archives and executables.

Use `--fail-on-regression` to exit with status 1 if the lower bound on any primary p95
change is positive. The bounds are the third and tenth sorted paired changes. Assuming
independent launches across pairs, this gives 96.14% coverage for a single median change.
There is no adjustment for multiple comparisons. Treat an alert as a reason to repeat
the test and investigate. An interval that crosses zero leaves the direction uncertain.
Missing samples, unsuccessful launches and unequal workloads always fail.
