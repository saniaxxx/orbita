# Intent dataset

Generated from:

- OHF-Voice/intents `sentences/ru` (CC BY 4.0, see the repository NOTICE),
- `deploy/home/home.json`, `deploy/tv/tv.json`,
- `deploy/home/devices.generated.json` (home-rack inventory),
- synthetic paraphrases, prefixes/suffixes and negatives.

Files:

| file | rows | purpose |
|---|---|---|
| `train.jsonl` | ~25k | training |
| `val.jsonl` | ~3.1k | validation / early stopping |
| `test.jsonl` | ~3.1k | held-out quality report |
| `schema.json` | — | intent/domain/BIO label order |

Each line: `{"text", "intent", "domain", "spans": [{"label","start","end"}], "template", "area"}`.
`start`/`end` are character offsets in `text`.

The split is stratified per intent. Re-generate with the offline generator in
`orbita-intents-train` (outside this repository) after changing devices or
adding reviewed journal phrases. Do not add private voice recordings or raw
journal lines here without owner approval and redaction.

OHF-Voice/intents is licensed CC BY 4.0:
<https://github.com/OHF-Voice/intents>
<https://creativecommons.org/licenses/by/4.0/>.
