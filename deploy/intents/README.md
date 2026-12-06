# Intent model (offline-trained, not in git)

Multi-head Russian intent/slot model for the station adapter:

- encoder `cointegrated/rubert-tiny2`, heads: `intent`, `domain`, BIO `slots`;
- training data: OHF-Voice/intents `sentences/ru` (CC BY 4.0, attribution below),
  `deploy/home/home.json`, `deploy/tv/tv.json`, `deploy/home/devices.generated.json`,
  synthetic paraphrases and negatives;
- trained offline on CT201 (`orbita-intent-train`, RTX 5060, torch 2.11+cu128);
  training scripts live outside this repository.

## Artifacts (not committed)

Put these in `/opt/orbita/models/intent-v1/` on CT111:

| file | SHA256 |
|---|---|
| `intent-v1.int8.onnx` (28 MB) | `8fd854865bbc8e88a58132fc3d990b01a28381318bee3a68918eaa487435144a` |
| `tokenizer.json` | `e1d2442083579183076235feae31b54324293725a02cd6459ae3a9c7c8eedb6f` |
| `model_card.json` | `46a8c4de23d0c0206bdbd1432c3de76740d5a287a6de3698e6d5942ccb4f5af6` |

`model_card.json` contains the label schema (intents, domains, slot labels) and
the held-out metrics. Current test: intent 99.81%, slots 99.81%, domains 99.72%; validation 99.59/99.78/99.84. A confidence threshold gates the model; below it the turn goes to the core.

## Adapter

```
INTENT_MODEL_DIR=/opt/orbita/models/intent-v1
INTENT_MODEL_THRESHOLD=0.50
```

The adapter runs **model-only**: the regex intent parser is no longer called in
the routing path. A confident model prediction is executed through the same
deterministic executors (light/curtain/TV/timer/NAS/search); low confidence,
`none`, or an unsupported family is sent to the core (Hermes) and recorded in
the miss journal. The model never publishes directly.

## License

OHF-Voice/intents is licensed CC BY 4.0. The derived training data and model
card must retain attribution, indicate modifications, and link the license:
<https://github.com/OHF-Voice/intents> / <https://creativecommons.org/licenses/by/4.0/>.

## Miss journal

The adapter appends JSONL records for turns the model could not route
(`model_none`, `low_confidence`, `no_canonical`, `no_executor`) and for turns
that fell through to the core (`core_fallback`):

```
INTENT_JOURNAL_PATH=/var/lib/orbita/intent-misses.jsonl   # default
```

Review the recent misses on CT111:

```sh
tail -n 200 /var/lib/orbita/intent-misses.jsonl |
  jq -r 'select(.reason != "core_fallback" or (.confidence // 1) < 0.5) |
         [.ts_ms, .reason, .confidence, .intent, .text] | @tsv'
```

Add reviewed phrases to the offline generator (`orbita-intents-train`), regenerate
`dataset/*.jsonl`, retrain and bump the model checksum. Do not commit raw journal
lines: they may contain private requests; only owner-approved, redacted phrases
belong in the dataset.
