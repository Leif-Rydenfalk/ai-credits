# ai-credits

Sell access to AI models you run yourself, with prepaid credits. People pay with M-Pesa on their phone and use any
OpenAI-compatible program. One small Rust program (about 6 MB of memory), one SQLite file.

**Status: test version.** It speaks to Safaricom's test system only and refuses the live one. All tests use a pretend
Safaricom and a pretend model; it has not been tried with a real Safaricom test account yet.

## Try it

You need Rust and a model server that speaks the OpenAI format, such as llama.cpp's `llama-server` on port 8081.

```bash
export MODELS='[{"id":"my-model","url":"http://127.0.0.1:8081","input":10000000,"output":40000000}]'
cargo run --release
```

Open http://127.0.0.1:18790. Prices are millionths of the currency for a million tokens: `40000000` is 40 KES.

| Setting | Meaning |
|---|---|
| `MODELS` | required; per model also `upstream_id`, `max_output` (1024) and `at_once` (4) |
| `BIND`, `DB`, `CURRENCY` | `127.0.0.1:18790`, `ai-credits.db`, `KES` |
| `MPESA_CONSUMER_KEY`, `MPESA_CONSUMER_SECRET`, `MPESA_SHORTCODE`, `MPESA_PASSKEY`, `PUBLIC_URL` | M-Pesa test account and the https address Safaricom can reach. Without them, paying by M-Pesa is off |
| `OPERATOR_TOKEN` | 32 characters or more; lets another payment program (cards) report money it received |

Put https in front of it before anybody else uses it. That proxy should also limit requests per visitor.

## Addresses

| | |
|---|---|
| `POST /v1/accounts` | a new account and its key, shown once |
| `GET /v1/credits` | the balance |
| `POST /v1/topups` `{"phone":"0712 345 678","amount":50}` | asks the phone; `GET /v1/topups/ID` tells how it went |
| `POST /v1/credits` `{"account","micros","reference"}` | operator only; the same reference counts once |
| `GET /v1/models`, `POST /v1/chat/completions` | as in the OpenAI format, streaming too. Text only |

## What it promises

- Nobody spends more than they paid. The most a request can cost is set aside first; what is not used is given back.
- A payment and a receipt count once, however often they are reported.
- A failed answer is free. When a caller hangs up, only the work the model did is charged.
- Safaricom does not sign its reports. So each payment gets its own secret address, and the request number and the exact
  amount must match, or nothing is credited.
- One phone is asked at most three times an hour, so nobody can use this to pester a stranger.
- Keys are stored as hashes. Phone numbers are not stored, only a scrambled mark that becomes useless
  at the next start. Questions and answers are not stored.

## What is missing before real money

- A Safaricom business account, and what the law asks of whoever sells prepaid credits in Kenya.
- Asking Safaricom again when a report never arrives. Today the operator has to credit such a payment by hand.
- Refunds, receipts for tax, and a way to replace a lost key.

## Tests

`cargo test`: no network, no money.

Licence: MIT or Apache-2.0, as you like.
