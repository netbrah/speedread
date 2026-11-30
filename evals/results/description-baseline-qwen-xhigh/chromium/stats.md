| Condition vs baseline | Metric | Ratio of medians [95% CI] | Ratio of means [95% CI] | Lower on tasks |
|---|---|---:|---:|---:|
| exclusive | Input tokens | 0.39 [0.34–0.56] | 0.42 [0.37–0.49] | 14/14 |
| exclusive | Model calls | 1.00 [1.00–1.33] | 1.06 [0.95–1.18] | 5/14 |
| dropin | Input tokens | 1.50 [1.15–1.54] | 1.28 [1.17–1.41] | 1/14 |
| dropin | Model calls | 1.33 [1.00–1.33] | 1.13 [1.05–1.23] | 2/14 |

| Model | Arm | Metric | Estimate | 95% CI (task-clustered) | Half-width | Tasks |
|---|---|---|---:|---:|---:|---:|
| qwen3.8-flash-next | dropin − baseline | trial adoption | 0.957 | [0.871, 1.000] | 0.064 | 14 |
| qwen3.8-flash-next | dropin − baseline | step share | 0.735 | [0.649, 0.807] | 0.079 | 14 |
| qwen3.8-flash-next | dropin − baseline | mean score | 0.000 | [0.000, 0.000] | 0.000 | 14 |
| qwen3.8-flash-next | dropin − baseline | pass@1 | 0.000 | [0.000, 0.000] | 0.000 | 14 |
