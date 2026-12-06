# orbita-ddg-search

Минимальный поисковый HTTP-сервис: **DuckDuckGo**, drop-in замена
JSON-эндпоинта SearXNG, который использует `orbita-mcp-search`.

Ветка `feat/ddg-search`. Яндекс-вариант сохранён отдельно в ветке
`feat/yandex-search` (коммит `96679fd`); этот крейт его не заменяет в той
ветке.

## Контракт

```
GET /search?q=<запрос>&format=json[&limit=N]
→ 200 {"results":[{"title":"…","url":"…","content":"…"}]}

GET /health
→ 200 {"status":"ok","service":"ddg-search","version":"…"}
```

Ошибки — JSON `{"error":"<код>","message":"…"}`:

| Статус | `error`        | Когда |
|---|---|---|
| 400 | `bad_request`    | нет `q`, он пуст или длиннее 499 символов |
| 429 | `rate_limited`   | локальный лимит запросов к DuckDuckGo исчерпан |
| 503 | `challenge`      | DDG вернул 202 / страницу `challenge-form` / `anomaly-modal` |
| 503 | `blocked`        | DDG ответил 403/429 |
| 502 | `upstream`       | таймаут, транспорт, неожиданный статус |

Поддерживается только первая страница веб-выдачи. Параметры SearXNG
`categories`, `pageno`, `time_range` и т.п. игнорируются; `format`
принимается для совместимости, ответ всегда JSON. Порт по умолчанию —
`:8888`, поэтому `SEARX_URL` у `orbita-mcp-search` менять не нужно.

## Запуск

```sh
cargo build --release -p orbita-ddg-search
HOST=127.0.0.1 PORT=8888 ./target/release/orbita-ddg-search
curl -s 'http://127.0.0.1:8888/health'
curl -s 'http://127.0.0.1:8888/search?q=%D0%BF%D0%BE%D0%B3%D0%BE%D0%B4%D0%B0&format=json'
```

### Переменные окружения

| Переменная | По умолчанию | Смысл |
|---|---|---|
| `HOST` | `0.0.0.0` | адрес прослушивания |
| `PORT` | `8888` | порт |
| `SEARCH_TIMEOUT` | `8` | таймаут запроса к DDG, с |
| `MAX_RESULTS` | `10` | сколько результатов запрашивать/отдавать |
| `CACHE_TTL_SECS` | `300` | TTL кэша одинаковых запросов |
| `CACHE_MAX_ENTRIES` | `256` | максимум записей кэша |
| `RATE_LIMIT_PER_MIN` | `20` | лимит запросов к DDG (он же размер burst) |
| `DDG_KL` | `wt-wt` | регион DDG: `wt-wt` — все, `ru-ru` — Россия, `us-en` — США |

## Как работает

- **Эндпоинт** `https://html.duckduckgo.com/html/` — no-JS HTML-выдача,
  которую использует SearXNG. Запрос — **POST**
  `application/x-www-form-urlencoded` с полями `q`, `b=` (первая страница) и
  `kl`.
- **Заголовки формы:** `Referer: https://html.duckduckgo.com/`,
  `Accept-Language`, `Sec-Fetch-Dest/Mode/Site/User` — то, что браузер
  отправляет при отправке этой формы. User-Agent — обычный desktop Firefox,
  не спуф официального приложения DDG.
- **Без сессионной cookie и без `vqd`.** По документации SearXNG для первой
  страницы сессия не нужна; `vqd` нужен только для следующих страниц,
  пагинации здесь нет. Живой POST выставил только `kl=wt-wt` cookie и всё
  равно ответил 202 — проблема не в отсутствии cookie.
- **Разбор** — `div#links > div.web-result`: ссылка `a.result__a` (заголовок
  и `href`), сниппет `a.result__snippet`. Рекламные карточки с классом
  `result--ad` пропускаются. Ссылки-редиректы
  `duckduckgo.com/l/?uddg=…` разворачиваются в настоящий URL
  (percent-decoding), HTML-сущности декодируются, результаты
  дедуплицируются по URL.
- **Кэш** (TTL, in-memory) и **rate limit** (token bucket) уменьшают число
  запросов к DDG. Кэшируются только успешные непустые ответы; ошибки не
  кэшируются.
- **Ноль ретраев, солверов и обхода капчи.** 202/капча и 403/429
  возвращаются вызывающему как есть: повтор запроса к уже
  заблокированному IP только ухудшает ситуацию.
- Запросы **не логируются целиком** — только длина запроса, факт
  кэш-попадания, число результатов и время.

## DuckDuckGo 202 и капча: честно

- **Живой зондаж 05.12.2026 (L2, домашний IP):** `GET
  html.duckduckgo.com/html/?q=…`, `POST html.duckduckgo.com/html/` с формой
  SearXNG и `GET lite.duckduckgo.com/lite/?q=…` — **все три ответили HTTP
  202** со страницей `anomaly-modal` / `challenge-form` («Unfortunately, bots
  use DuckDuckGo too»). Результатов в ответе нет.
- **202 — это не пустая выдача, а челлендж.** Сервис отвечает
  `503 {"error":"challenge"}`, ничего не решает и не повторяет. Переход с
  html на lite не помогает: lite в том же прогоне тоже отдал 202, поэтому
  выбран html — у него стабильнее разметка и его использует SearXNG.
- **Лечение без обхода капчи не гарантировано.** По документации SearXNG
  блокировка привязана к IP: она может сняться после ~часа без запросов или
  после обычного поиска из настоящего браузера с того же IP. Сервис этого
  автоматически не делает. Если внешний IP уже помечен, выдача не появится,
  пока блокировка не снимется; операционное решение — другой egress, а не
  солвер.
- **ToS.** У DuckDuckGo нет бесплатного API с ключом; HTML-эндпоинты
  предназначены для браузера. Автоматическое чтение может нарушать условия
  использования. Сервис рассчитан на личный домашний ассистент с малым
  объёмом запросов, не на публичный прокси.

## Ограничения

- Только первая страница; пагинация и `vqd` не поддерживаются.
- Разметка DDG может измениться: тогда результат станет пустым. Это сигнал
  переснять фикстуру `tests/fixtures/ddg_serp.html`, а не доказательство
  «ничего не нашлось». Кэш и ошибки это не маскируют.
- `DDG_KL` влияет на региональную выдачу; значения проверяются только на
  стороне DDG. По умолчанию — все регионы.
- Лимит длины запроса — 499 символов (ограничение DDG), иначе 400.

## Атрибуция

- [DuckDuckGo](https://duckduckgo.com/) — источник выдачи; HTML/lite
  эндпоинты, ToS и поведение 202.
- [SearXNG, `searx/engines/duckduckgo.py`](https://github.com/searxng/searxng/blob/master/searx/engines/duckduckgo.py)
  (AGPL-3.0-or-later) — референс формы POST, набора заголовков и
  XPath-селекторов `web-result` / `result__a` / `result__snippet`. Код не
  копировался; реализация на Rust самостоятельная.
- [`mouseos/ZeroSearch_MCP`](https://github.com/mouseos/ZeroSearch_MCP) (MIT) —
  декодер HTML-сущностей и очистка текста (`decode_entities`, `clean_text`),
  перенесённые из Яндекс-крейта.

## Проверка и установка

Ветка `feat/ddg-search`, создана от `feat/yandex-search`. Офлайн-проверка:
`cargo fmt --all --check`,
`cargo clippy --workspace --all-targets -- -D warnings`,
`cargo test --workspace` (с `CARGO_TARGET_DIR=/tmp/orbita-target`).
Уровень проверки — **L2** (офлайн, фикстуры и локальный fake-upstream).

- Фикстуры `ddg_serp.html`, `ddg_serp_empty.html`, `ddg_challenge.html` —
  синтетические, снятые по актуальной разметке и маркерам живого 202;
  реальная выдача 200 в этом прогоне не получена (IP получал 202).
- HTTP-тесты поднимают локальный axum-сервер и проверяют POST-форму,
  разбор фикстуры, 202/200-challenge, 403/429, 303 и таймаут без сети.
- L3/L4 не выполнялись: сервис **не установлен**, production CT111/CT103 не
  затрагивались, `SEARX_URL` не менялся.

`deploy/systemd/orbita-ddg-search.service` подготовлен для CT111 (`:8888`),
но не устанавливался. Откат, если сервис когда-либо будет установлен:
`systemctl disable --now orbita-ddg-search` и вернуть прежний `SEARX_URL`.
