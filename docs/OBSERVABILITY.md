# Errors, logs and traces

PyOutreach can send its errors, logs and traces to Datadog, Grafana, Elastic or any other tool that takes OpenTelemetry (OTLP). It sends nothing until you give it an address. PyOutreach, PyCustomerHub, Squid-CRM and PyReverseETL use the same settings, and a request that passes through several of them is one trace.

## Set it up

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
export OTEL_RESOURCE_ATTRIBUTES=deployment.environment.name=production
```

Restart PyOutreach and look for the service `pyoutreach`.

| Setting | |
|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Where to send. `/v1/traces` and `/v1/logs` are added to it |
| `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`, `OTEL_EXPORTER_OTLP_LOGS_ENDPOINT` | The full address for one kind only |
| `OTEL_EXPORTER_OTLP_HEADERS` | Headers such as a key: `name=value,name=value`. Keep it in your secret manager |
| `OTEL_SERVICE_NAME` | Another name than `pyoutreach` |
| `OTEL_RESOURCE_ATTRIBUTES` | Added to everything, for example the environment |
| `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG` | Fewer traces: `parentbased_traceidratio` and `0.1` keep one in ten |
| `OTEL_TRACES_EXPORTER=none`, `OTEL_LOGS_EXPORTER=none` | Turns one of them off |
| `OTEL_SDK_DISABLED=true` | Turns everything off |

Only OTLP over HTTP with protobuf is spoken, usually port 4318. The gRPC port 4317 does not work.

### Datadog

**Through the Datadog Agent**, which also takes logs if you allow it:

```bash
# For the Agent
DD_OTLP_CONFIG_RECEIVER_PROTOCOLS_HTTP_ENDPOINT=0.0.0.0:4318
DD_OTLP_CONFIG_LOGS_ENABLED=true
DD_LOGS_ENABLED=true
# For PyOutreach
OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4318
```

**Without an Agent**, straight to Datadog. The address depends on your Datadog site; take it from [Datadog's page](https://docs.datadoghq.com/opentelemetry/setup/otlp_ingest/):

```bash
OTEL_EXPORTER_OTLP_LOGS_ENDPOINT=https://<address for logs>/v1/logs
OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=https://<address for traces>/v1/traces
OTEL_EXPORTER_OTLP_HEADERS=dd-api-key=<your key>
```

### Any other tool

Send to an [OpenTelemetry Collector](https://opentelemetry.io/docs/collector/), and let it pass everything on.

## What is sent

**Traces.** One span for each request, one for each step of a journey (`take a journey further`) and one for each message sent (`send a message`), with the id of the run or message. The header `traceparent` is taken from the caller and sent on to PyCustomerHub, not to channels, providers or agents outside.

A message is sent some time after the event that caused it, so it is a trace of its own. The id of the message leads from one to the other: `GET /v1/message-outcomes` names its `execution_id`.

**Logs.** What `RUST_LOG` lets through (`info` without it), errors above all: refused deliveries, unreachable services, crashed tasks. An error during a request or a message carries its trace id.

## What is not sent

- **Who a message was for, and what it said.** Before a log line leaves, email addresses, telephone numbers, long keys and everything after the `?` of an address are replaced with `[email]`, `[number]` or `[secret]`. Ids in the form of a UUID stay, so that you can find the record.
- **Addresses of requests.** A trace names the route, such as `/v1/customers/:id`, not the path.
- **Metrics.** `GET /metrics` offers them to Prometheus (`PYOUTREACH_METRICS_TOKEN`), and the Datadog Agent can read that page too.

This looks for patterns. A person's name inside a database's or provider's error text is not recognised, so treat the logs as confidential.

If the address cannot be reached, PyOutreach works on as before, and what could not be sent is lost. The logs on the screen are not changed by any of this.

## Tested

An automated test sends to a stand-in for a Collector and reads what arrives: names, trace ids, headers, and that no address, number or key is in it. `tests/integration/test_whatsapp_loop.py` does the same with all four products running, and finds a sync and what it calls in one trace. It has not been tried with a real Datadog account.
