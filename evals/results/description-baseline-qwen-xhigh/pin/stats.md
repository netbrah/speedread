| Condition vs baseline | Metric | Ratio of medians [95% CI] | Ratio of means [95% CI] | Lower on tasks |
|---|---|---:|---:|---:|
| exclusive | Input tokens | 0.40 [0.37–0.56] | 0.44 [0.37–0.54] | 13/13 |
| exclusive | Model calls | 1.00 [1.00–1.00] | 1.02 [0.93–1.13] | 6/13 |
| dropin | Input tokens | 1.15 [1.07–1.53] | 1.25 [1.13–1.37] | 1/13 |
| dropin | Model calls | 1.00 [1.00–1.33] | 1.10 [1.00–1.20] | 3/13 |

| Model | Arm | Metric | Estimate | 95% CI (task-clustered) | Half-width | Tasks |
|---|---|---|---:|---:|---:|---:|
| qwen3.8-flash-next | dropin − baseline | trial adoption | 0.892 | [0.723, 1.000] | 0.138 | 13 |
| qwen3.8-flash-next | dropin − baseline | step share | 0.605 | [0.467, 0.733] | 0.133 | 13 |
| qwen3.8-flash-next | dropin − baseline | mean score | 0.000 | [0.000, 0.000] | 0.000 | 13 |
| qwen3.8-flash-next | dropin − baseline | pass@1 | 0.000 | [0.000, 0.000] | 0.000 | 13 |
