#!/usr/bin/env python3
"""Generates deploy/grafana/dashboards/*.json. Edit the tables here, not the JSON."""
import json, pathlib

R = "[$__rate_interval]"
def q(p, m, by=""):
    by = "le" + (", " + by if by else "")
    return f"histogram_quantile({p}, sum by ({by}) (rate(sluice_{m}_bucket{R})))"
def rate(m, by): return f"sum by ({by}) (rate(sluice_{m}_total{R}))"

# title -> [(panel, unit, [(expr, legend)])]
D = {
 "Gateway Overview": [("Requests by status","reqps",[(rate("requests","status"),"{{status}}")]),("Active","short",[("sluice_requests_active","requests"),("sluice_streams_active","streams"),("sluice_queue_depth","queued")]),("Request duration","s",[(q(p,"request_duration_seconds"),f"p{int(p*100)}") for p in (.5,.95,.99)]),("Gateway processing","s",[(q(p,"gateway_overhead_seconds"),f"p{int(p*100)}") for p in (.5,.95,.99)])],
 "Provider Performance": [("Errors by provider","ops",[(rate("provider_errors","provider, class"),"{{provider}} {{class}}")]),("Circuit state (2 = open)","short",[('sluice_circuit_breaker_state{target=~"provider:.*"}',"{{target}}")]),("Retries","ops",[(rate("provider_retries","provider"),"{{provider}}")]),("Failovers","ops",[(rate("provider_failovers","provider"),"{{provider}}")])],
 "Model Comparison": [("Requests by model","reqps",[(rate("requests","model"),"{{model}}")]),("Time to first token p95","s",[(q(.95,"ttft_seconds","model"),"{{model}}")]),("Output tokens per second","short",[(rate("output_tokens","model"),"{{model}}")]),("Cost rate (micro-units/s)","short",[(rate("cost_microunits","model"),"{{model}}")])],
 "Token & Cost": [("Input tokens","short",[(rate("input_tokens","model"),"{{model}}")]),("Output tokens","short",[(rate("output_tokens","model"),"{{model}}")]),("Reasoning tokens","short",[(rate("reasoning_tokens","model"),"{{model}}")]),("Cost, last 24 h","short",[("sum by (model) (increase(sluice_cost_microunits_total[24h])) / 1e6","{{model}}")])],
 "Budget": [("Utilization","percentunit",[("sluice_budget_utilization_ratio","{{limit}}")]),("Reserved or uncertain (currency)","short",[("sluice_budget_reserved_microunits / 1e6","reserved")]),("Refusals","ops",[(rate("budget_rejections","reason"),"{{reason}}")]),("Reservation latency","s",[(q(p,"accounting_duration_seconds"),f"p{int(p*100)}") for p in (.5,.95,.99)])],
 "Streaming": [("Open streams","short",[("sluice_streams_active","streams")]),("Interruptions","ops",[(rate("stream_interruptions","provider"),"{{provider}}")]),("Time to first token","s",[(q(p,"ttft_seconds"),f"p{int(p*100)}") for p in (.5,.95,.99)]),("Hedged attempts","ops",[(f"rate(sluice_hedged_attempts_total{R})","hedges")])],
 "MCP Security": [("Tool calls","ops",[(rate("tool_calls","server, outcome"),"{{server}} {{outcome}}")]),("Refused tool calls","ops",[(rate("tool_rejections","server, reason"),"{{server}} {{reason}}")]),("Rejected credentials","ops",[(f"rate(sluice_auth_failures_total{R})","failures")]),("Schema repairs","ops",[(rate("schema_repairs","stage, outcome"),"{{stage}} {{outcome}}")])],
 "System Resources": [("Resident memory","bytes",[("sluice_process_resident_memory_bytes","rss")]),("Database backlog","short",[("sluice_database_backlog","jobs")]),("Dropped telemetry","ops",[(rate("telemetry_dropped","kind"),"{{kind}}")]),("Configuration reloads","short",[("sum by (result) (increase(sluice_config_reload_total[1h]))","{{result}}")])],
 "Cache Efficiency": [("Hit ratio","percentunit",[(f"sum(rate(sluice_cache_hits_total{R})) / (sum(rate(sluice_cache_hits_total{R})) + sum(rate(sluice_cache_misses_total{R})))","hit ratio")]),("Hits","ops",[(rate("cache_hits","kind"),"{{kind}}")]),("Misses","ops",[(f"rate(sluice_cache_misses_total{R})","misses")]),("Context tokens saved","short",[(f"rate(sluice_context_tokens_saved_total{R})","tokens/s")])],
 "Error & Failover": [("Error ratio","percentunit",[(f'sum(rate(sluice_requests_total{{status=~"error|interrupted"}}{R})) / sum(rate(sluice_requests_total{R}))',"errors")]),("Failure classes","ops",[(rate("provider_errors","class"),"{{class}}")]),("Failovers","ops",[(rate("provider_failovers","provider"),"{{provider}}")]),("Open circuits","short",[("count(sluice_circuit_breaker_state == 2) or vector(0)","open")])],
}
out = pathlib.Path(__file__).resolve().parent.parent / "deploy/grafana/dashboards"
for title, panels in D.items():
    slug = "sluice-" + title.lower().replace(" & ", "-").replace(" ", "-")
    doc = {"uid": slug, "title": title, "tags": ["sluice"], "schemaVersion": 39, "refresh": "30s", "time": {"from": "now-6h", "to": "now"}, "panels": [
        {"id": i + 1, "type": "timeseries", "title": t, "datasource": {"type": "prometheus", "uid": "prometheus"}, "gridPos": {"x": 12 * (i % 2), "y": 9 * (i // 2), "w": 12, "h": 9},
         "fieldConfig": {"defaults": {"unit": u, "min": 0, "custom": {"lineWidth": 2, "fillOpacity": 8}}, "overrides": []}, "options": {"legend": {"displayMode": "list", "placement": "bottom"}, "tooltip": {"mode": "multi", "sort": "desc"}},
         "targets": [{"refId": chr(65 + k), "expr": e, "legendFormat": l} for k, (e, l) in enumerate(ts)]} for i, (t, u, ts) in enumerate(panels)]}
    (out / f"{slug}.json").write_text(json.dumps(doc, indent=1) + "\n")
