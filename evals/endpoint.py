#!/usr/bin/env python3
"""Where a trial's model calls go.

The default is Grok CLI's own catalog (no custom base URL). An on-prem
OpenAI-compatible gateway is opt-in. The secret stays in the environment;
this module only ever handles the variable's name.

Grok CLI reads a custom endpoint from the trial ``GROK_HOME`` config, not
from a flag. See ``model_sections``.
"""

from __future__ import annotations

import json
import os
import ssl
import urllib.error
import urllib.request
from pathlib import Path

ENV_BASE_URL = "SPEEDREAD_BASE_URL"
ENV_MODELS = "SPEEDREAD_MODELS"
ENV_API_KEY_ENV = "SPEEDREAD_API_KEY_ENV"
ENV_AUTH_HEADER_ENV = "SPEEDREAD_AUTH_HEADER_ENV"
ENV_API_BACKEND = "SPEEDREAD_API_BACKEND"
ENV_REASONING_EFFORT = "SPEEDREAD_REASONING_EFFORT"
ENV_MODEL_FAMILY = "SPEEDREAD_MODEL_FAMILY"

# grok_eval's historical default when nobody sets a model.
GROK_EVAL_DEFAULT_MODELS = "grok-4.7"
VALID_BACKENDS = ("chat_completions", "responses", "messages")
VALID_EFFORTS = ("none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra")


def add_arguments(parser, *, default_models: str):
    """Flags. ``None`` means "not passed", so an env var can still win."""
    parser.add_argument("--base-url", default=None,
                        help=f"OpenAI-compatible base URL (env {ENV_BASE_URL}). Unset keeps Grok's own API.")
    parser.add_argument("--models", default=None,
                        help=f"comma-separated model ids (env {ENV_MODELS}; default {default_models})")
    parser.add_argument("--api-key-env", default=None,
                        help=f"name of the env var that holds the key, not the key (env {ENV_API_KEY_ENV})")
    parser.add_argument("--auth-header-env", default=None,
                        help=f"optional env var holding full Authorization header value for SGLang/on-prem (env {ENV_AUTH_HEADER_ENV})")
    parser.add_argument("--api-backend", default=None, choices=VALID_BACKENDS,
                        help=f"Grok model api_backend: chat_completions, responses, or messages (env {ENV_API_BACKEND})")
    parser.add_argument("--reasoning-effort", default=None,
                        help=f"reasoning effort passed to Grok CLI and model config, e.g. xhigh (env {ENV_REASONING_EFFORT})")
    parser.add_argument("--model-family", default=None,
                        help=f"optional model_family in Grok config, e.g. qwen (env {ENV_MODEL_FAMILY})")


def _pick(flag, env_name, default, environ):
    if flag is not None:
        return flag
    env = environ.get(env_name)
    if env:
        return env
    return default


def resolve(
    flag_base_url,
    flag_models,
    flag_api_key_env,
    *,
    default_models,
    environ=None,
    flag_auth_header_env=None,
    flag_api_backend=None,
    flag_reasoning_effort=None,
    flag_model_family=None,
):
    """Flag, then env, then default. A custom base URL requires a key-var name."""
    environ = os.environ if environ is None else environ
    base = _pick(flag_base_url, ENV_BASE_URL, None, environ)
    models_raw = _pick(flag_models, ENV_MODELS, default_models, environ)
    key_env = _pick(flag_api_key_env, ENV_API_KEY_ENV, None, environ)
    auth_header_env = _pick(flag_auth_header_env, ENV_AUTH_HEADER_ENV, None, environ)
    api_backend = _pick(flag_api_backend, ENV_API_BACKEND, "chat_completions", environ)
    reasoning_effort = _pick(flag_reasoning_effort, ENV_REASONING_EFFORT, None, environ)
    model_family = _pick(flag_model_family, ENV_MODEL_FAMILY, None, environ)
    if isinstance(base, str):
        base = base.strip().rstrip("/") or None
    if isinstance(key_env, str):
        key_env = key_env.strip() or None
    if isinstance(auth_header_env, str):
        auth_header_env = auth_header_env.strip() or None
    if isinstance(api_backend, str):
        api_backend = api_backend.strip() or "chat_completions"
    if isinstance(reasoning_effort, str):
        reasoning_effort = reasoning_effort.strip() or None
    if isinstance(model_family, str):
        model_family = model_family.strip() or None
    models = [part.strip() for part in (models_raw or "").split(",") if part.strip()]
    if not models:
        raise SystemExit("no models configured")
    if base and not (base.startswith("http://") or base.startswith("https://")):
        raise SystemExit(f"base URL must be http or https, got {base!r}")
    if key_env and not key_env.isidentifier():
        raise SystemExit(f"api key env var name is not an identifier: {key_env!r}")
    if auth_header_env and not auth_header_env.isidentifier():
        raise SystemExit(f"auth header env var name is not an identifier: {auth_header_env!r}")
    if api_backend not in VALID_BACKENDS:
        raise SystemExit(f"api_backend must be one of {VALID_BACKENDS}, got {api_backend!r}")
    if reasoning_effort and reasoning_effort not in VALID_EFFORTS:
        raise SystemExit(f"reasoning_effort must be one of {VALID_EFFORTS}, got {reasoning_effort!r}")
    if base and not key_env:
        raise SystemExit(
            f"a custom base URL needs --api-key-env or {ENV_API_KEY_ENV} "
            "(the variable's name, not the secret)"
        )
    return {
        "base_url": base,
        "models": models,
        "api_key_env": key_env,
        "auth_header_env": auth_header_env,
        "api_backend": api_backend,
        "reasoning_effort": reasoning_effort,
        "model_family": model_family,
    }


def credential_literals(endpoint, environ=None):
    """Non-placeholder secret substrings to scrub from logs and transcripts."""
    environ = os.environ if environ is None else environ
    out = []
    for key in (endpoint.get("api_key_env"), endpoint.get("auth_header_env")):
        if not key:
            continue
        val = environ.get(key) or ""
        if len(val) >= 16:
            out.append(val)
            if val.startswith(("Bearer ", "Basic ")) and len(val.split(" ", 1)[1]) >= 8:
                out.append(val.split(" ", 1)[1])
    return out


def redact(text, secret):
    if not text:
        return text
    secrets = [secret] if isinstance(secret, str) else list(secret or [])
    for item in secrets:
        if item and item in text:
            text = text.replace(item, "[redacted]")
    return text


def public_view(endpoint, secret=None):
    """Fields safe to print. Never includes a key value."""
    view = {
        "base_url": endpoint["base_url"],
        "models": list(endpoint["models"]),
        "api_key_env": endpoint["api_key_env"],
    }
    for extra in ("auth_header_env", "api_backend", "reasoning_effort", "model_family"):
        if endpoint.get(extra):
            view[extra] = endpoint[extra]
    if secret:
        blob = redact(json.dumps(view), secret)
        view = json.loads(blob)
    return view


def model_sections(endpoint):
    """TOML ``[model.*]`` blocks for one trial's GROK_HOME.

    Grok CLI selects ``-m`` against the section key and sends ``model`` to
    ``base_url``. ``env_key`` and ``env_http_headers`` carry variable names
    only; secret values are never written to disk.
    """
    base = endpoint.get("base_url")
    if not base:
        return ""
    lines = []
    effort = endpoint.get("reasoning_effort")
    default_model = endpoint["models"][0]
    lines += [
        "",
        "[models]",
        f"default = {_q(default_model)}",
    ]
    if effort:
        lines.append(f"default_reasoning_effort = {_q(effort)}")
    lines += [
        "",
        "[features]",
        "turn_summary = false",
    ]
    key_env = endpoint.get("api_key_env")
    auth_header_env = endpoint.get("auth_header_env")
    backend = endpoint.get("api_backend") or "chat_completions"
    family = endpoint.get("model_family")
    for model in endpoint["models"]:
        quoted = _q(model)
        lines += [
            "",
            f"[model.{quoted}]",
            f"model = {quoted}",
            f"base_url = {_q(base)}",
            f"name = {quoted}",
            f"api_backend = {_q(backend)}",
            "context_window = 262144",
            "max_completion_tokens = 128000",
        ]
        if family:
            lines.append(f"model_family = {_q(family)}")
        if key_env:
            lines.append(f"env_key = {_q(key_env)}")
        if auth_header_env:
            lines.append(f'env_http_headers = {{ Authorization = {_q(auth_header_env)} }}')
        if effort:
            lines.append("supports_reasoning_effort = true")
            lines.append(
                f'reasoning_efforts = [{{ value = {_q(effort)}, label = {_q(effort)}, default = true }}]'
            )
    return "\n".join(lines) + "\n"


def _q(value):
    return '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'


def models_url(base_url):
    return base_url.rstrip("/") + "/models"


def _ssl_context(environ):
    ca = environ.get("GROK_EXTRA_CA_BUNDLE") or environ.get("SSL_CERT_FILE") or ""
    if ca and Path(ca).is_file():
        return ssl.create_default_context(cafile=ca)
    return None


def list_model_ids(base_url, api_key_env, environ=None, timeout=15, auth_header_env=None):
    """GET ``{base}/models``. Returns ids. Does not return the key."""
    environ = os.environ if environ is None else environ
    if not api_key_env:
        raise SystemExit("preflight needs the name of the API-key env var")
    secret = environ.get(api_key_env)
    if not secret:
        raise SystemExit(f"{api_key_env} is unset")
    auth_val = environ.get(auth_header_env) if auth_header_env else None
    if auth_header_env and not auth_val:
        raise SystemExit(f"{auth_header_env} is unset")
    auth_header = auth_val if auth_val else ("Bearer " + secret)
    secrets = [s for s in (secret, auth_val) if s]
    request = urllib.request.Request(
        models_url(base_url),
        headers={"Authorization": auth_header, "Accept": "application/json"},
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout, context=_ssl_context(environ)) as response:
            body = response.read().decode()
    except urllib.error.HTTPError as exc:
        detail = redact(exc.read().decode(errors="replace")[:300], secrets)
        raise SystemExit(f"preflight {models_url(base_url)} returned HTTP {exc.code}: {detail}") from exc
    except urllib.error.URLError as exc:
        raise SystemExit(f"preflight could not reach {models_url(base_url)}: {redact(str(exc.reason), secrets)}") from exc
    try:
        payload = json.loads(body)
    except json.JSONDecodeError as exc:
        raise SystemExit("preflight: /models did not return JSON") from exc
    data = payload.get("data") if isinstance(payload, dict) else None
    if not isinstance(data, list):
        raise SystemExit("preflight: /models JSON has no data list")
    ids = []
    for item in data:
        if isinstance(item, dict) and isinstance(item.get("id"), str):
            ids.append(item["id"])
        elif isinstance(item, str):
            ids.append(item)
    return ids


def preflight_report(endpoint, environ=None):
    """Text for stdout. The key value is redacted if it somehow appears."""
    environ = os.environ if environ is None else environ
    secrets = credential_literals(endpoint, environ)
    secret_single = environ.get(endpoint["api_key_env"] or "", "")
    if secret_single:
        secrets.append(secret_single)
    ids = list_model_ids(
        endpoint["base_url"],
        endpoint["api_key_env"],
        environ,
        auth_header_env=endpoint.get("auth_header_env"),
    )
    missing = [model for model in endpoint["models"] if model not in ids]
    lines = [
        f"preflight {models_url(endpoint['base_url'])}",
        f"key_env {endpoint['api_key_env']} is set",
    ]
    if endpoint.get("auth_header_env"):
        lines.append(f"auth_header_env {endpoint['auth_header_env']} is set")
    lines.append("models " + ", ".join(ids))
    if missing:
        lines.append("missing " + ", ".join(missing))
    text = "\n".join(lines) + "\n"
    text = redact(text, secrets)
    if missing:
        raise SystemExit(text)
    return text
