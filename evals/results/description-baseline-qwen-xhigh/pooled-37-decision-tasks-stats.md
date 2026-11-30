| Condition vs baseline | Metric | Ratio of medians [95% CI] | Ratio of means [95% CI] | Lower on tasks |
|---|---|---:|---:|---:|
| exclusive | Input tokens | 0.40 [0.39–0.52] | 0.46 [0.41–0.54] | 37/37 |
| exclusive | Model calls | 1.00 [1.00–1.00] | 1.09 [1.02–1.18] | 12/37 |
| dropin | Input tokens | 1.23 [1.14–1.54] | 1.32 [1.22–1.42] | 3/37 |
| dropin | Model calls | 1.00 [1.00–1.33] | 1.17 [1.10–1.25] | 7/37 |

| Model | Arm | Metric | Estimate | 95% CI (task-clustered) | Half-width | Tasks |
|---|---|---|---:|---:|---:|---:|
| qwen3.8-flash-next | dropin − baseline | trial adoption | 0.870 | [0.778, 0.951] | 0.086 | 37 |
| qwen3.8-flash-next | dropin − baseline | step share | 0.666 | [0.587, 0.741] | 0.077 | 37 |
| qwen3.8-flash-next | dropin − baseline | mean score | 0.000 | [0.000, 0.000] | 0.000 | 37 |
| qwen3.8-flash-next | dropin − baseline | pass@1 | 0.000 | [0.000, 0.000] | 0.000 | 37 |
