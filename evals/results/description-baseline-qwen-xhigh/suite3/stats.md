| Condition vs baseline | Metric | Ratio of medians [95% CI] | Ratio of means [95% CI] | Lower on tasks |
|---|---|---:|---:|---:|
| exclusive | Input tokens | 0.60 [0.41–0.88] | 0.56 [0.39–0.81] | 10/10 |
| exclusive | Model calls | 1.50 [1.00–2.00] | 1.26 [1.08–1.48] | 1/10 |
| dropin | Input tokens | 1.69 [1.15–2.29] | 1.48 [1.19–1.83] | 1/10 |
| dropin | Model calls | 1.50 [1.00–2.00] | 1.35 [1.14–1.57] | 2/10 |

| Model | Arm | Metric | Estimate | 95% CI (task-clustered) | Half-width | Tasks |
|---|---|---|---:|---:|---:|---:|
| qwen3.8-flash-next | dropin − baseline | trial adoption | 0.720 | [0.500, 0.920] | 0.210 | 10 |
| qwen3.8-flash-next | dropin − baseline | step share | 0.650 | [0.453, 0.823] | 0.185 | 10 |
| qwen3.8-flash-next | dropin − baseline | mean score | 0.000 | [0.000, 0.000] | 0.000 | 10 |
| qwen3.8-flash-next | dropin − baseline | pass@1 | 0.000 | [0.000, 0.000] | 0.000 | 10 |
