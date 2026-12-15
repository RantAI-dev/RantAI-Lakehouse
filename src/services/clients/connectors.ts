import type {
  ApproveSchemaChangeRequest,
  ApproveSchemaChangeResponse,
  Connector,
  ConnectorDetail,
  ConnectorRunList,
  ConnectorRunLog,
  ConnectorService,
  ConnectorTestResult,
  ConnectorType,
  CreateConnectorInput,
  CreateConnectorResponse,
  ChangeCaptureState,
  LagLimitResponse,
  DiscoveryAnswer,
  IngestibleConnector,
  IngestRunResult,
  IngestSpec,
  IngestSpecInput,
  OAuthSignOut,
  OAuthStart,
  OAuthStatus,
  ProbeHistoryResponse,
  PauseConnectorResponse,
  RestartCaptureResponse,
  ResumeConnectorResponse,
  RotateConnectorSecretRequest,
  RotateConnectorSecretResponse,
  SchemaChangeList,
  CredentialSettings,
  SetConnectorCredentialRequest,
  SetConnectorCredentialResponse,
  UpdateConnectorInput,
} from "../contracts/connectors";
import { apiFetch } from "../http";
import { ServiceError, deniedFor } from "../errors";

/**
 * ConnectorService is real — connector definitions (source/sink) go through
 * the `/api/connectors` route, backed by Postgres (`lakehouse-store`, Task 2.7).
 *
 * CREDENTIAL NOTE: `CreateConnectorInput.credential` (ADR 0002 Addendum 3)
 * chooses a source/kind, never a reference NAME — the server derives the
 * actual reference from the id it generates. With `source: "managed"`
 * (Addendum 4) the user's value travels in `credential.values` (or later
 * through `setCredential`) and the server stores it; it is WRITE-ONLY —
 * never returned, logged, or displayed. `Connector`/`ConnectorDetail` carry
 * no field for a value, only whether it is managed and its kind.
 *
 * `testConnection` here NOW performs a real network probe — but only for
 * PostgreSQL and S3-compatible object storage, the only two types this build
 * knows how to reach. Other types (Kafka, MQTT, MongoDB, etc.) return
 * `supported: false` rather than a fabricated result. See
 * `rust/crates/lakehouse-api/src/connector_probe.rs` for the implementation
 * and `rust/crates/lakehouse-store/src/connectors.rs` for the full
 * credential design rationale.
 */

async function getJson<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await apiFetch(url, init);
  const json = await res.json();
  if (!res.ok) {
    // QA LH-DATA-9-20 (WEB-11): Sources said "Request could not be processed" for a missing permission.
    const denied = deniedFor(res.status, json);
    if (denied) throw denied;
    const kind = res.status === 404 ? "not_found" : res.status >= 500 ? "unavailable" : "invalid_request";
    throw new ServiceError(kind, json?.error ?? `Failed (${res.status})`, res.status);
  }
  return json as T;
}

async function postJson<T>(url: string, body: unknown, signal?: AbortSignal): Promise<T> {
  const res = await apiFetch(url, {
    method: "POST",
    headers: body === undefined ? undefined : { "Content-Type": "application/json" },
    body: body === undefined ? undefined : JSON.stringify(body),
    signal,
  });
  const json = await res.json();
  if (!res.ok) {
    const denied = deniedFor(res.status, json);
    if (denied) throw denied;
    const kind = res.status === 404 ? "not_found" : res.status >= 500 ? "unavailable" : "invalid_request";
    throw new ServiceError(kind, json?.error ?? `Failed (${res.status})`, res.status);
  }
  return json as T;
}

async function sendJson<T>(
  method: "PUT" | "PATCH",
  url: string,
  body: unknown,
  signal?: AbortSignal
): Promise<T> {
  const res = await apiFetch(url, {
    method,
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
    signal,
  });
  // `PUT .../tenant` answers 204 with no body.
  const json = res.status === 204 ? null : await res.json().catch(() => null);
  if (!res.ok) {
    const denied = deniedFor(res.status, json);
    if (denied) throw denied;
    const kind = res.status === 404 ? "not_found" : res.status >= 500 ? "unavailable" : "invalid_request";
    throw new ServiceError(kind, json?.error ?? `Failed (${res.status})`, res.status);
  }
  return json as T;
}

function putJson<T>(url: string, body: unknown, signal?: AbortSignal): Promise<T> {
  return sendJson<T>("PUT", url, body, signal);
}

export const postgresConnectorService: ConnectorService = {
  listConnectors(signal) {
    return getJson<Connector[]>("/api/connectors", { signal });
  },
  getConnector(id, signal) {
    return getJson<ConnectorDetail>(`/api/connectors/${encodeURIComponent(id)}`, { signal });
  },
  createConnector(input: CreateConnectorInput, signal) {
    return postJson<CreateConnectorResponse>("/api/connectors", input, signal);
  },
  testConnection(id, signal) {
    return postJson<ConnectorTestResult>(`/api/connectors/${encodeURIComponent(id)}/test`, undefined, signal);
  },
  getIngestSpec(id, signal) {
    return getJson<IngestSpec>(`/api/connectors/${encodeURIComponent(id)}/ingest-spec`, { signal });
  },
  setIngestSpec(id, input: IngestSpecInput, signal) {
    return putJson<IngestSpec>(`/api/connectors/${encodeURIComponent(id)}/ingest-spec`, input, signal);
  },
  listTypes(signal) {
    return getJson<ConnectorType[]>("/api/connectors/types", { signal });
  },
  getCredentialSettings(signal) {
    return getJson<CredentialSettings>("/api/connectors/credential-settings", { signal });
  },
  getOAuthStatus(id, signal) {
    return getJson<OAuthStatus>(`/api/connectors/${encodeURIComponent(id)}/oauth`, { signal });
  },
  startOAuth(id, signal) {
    return postJson<OAuthStart>(`/api/connectors/${encodeURIComponent(id)}/oauth/start`, undefined, signal);
  },
  signOutOAuth(id, signal) {
    return postJson<OAuthSignOut>(`/api/connectors/${encodeURIComponent(id)}/oauth/sign-out`, undefined, signal);
  },
  listIngestible(signal) {
    return getJson<IngestibleConnector[]>("/api/connectors/ingestible", { signal });
  },
  startDiscovery(id, kind, request, signal) {
    return postJson<DiscoveryAnswer>(
      `/api/connectors/${encodeURIComponent(id)}/discovery/${kind}`,
      request,
      signal
    );
  },
  getDiscovery(id, kind, signal) {
    return getJson<DiscoveryAnswer>(`/api/connectors/${encodeURIComponent(id)}/discovery/${kind}`, { signal });
  },
  runIngest(id, signal, table) {
    return postJson<IngestRunResult>(`/api/connectors/${encodeURIComponent(id)}/ingest/run`, table, signal);
  },
  listConnectorRuns(connectorId, signal) {
    return getJson<ConnectorRunList>(`/api/connectors/${encodeURIComponent(connectorId)}/runs`, { signal });
  },
  getConnectorRunLog(connectorId, runId, signal) {
    return getJson<ConnectorRunLog>(
      `/api/connectors/${encodeURIComponent(connectorId)}/runs/${encodeURIComponent(runId)}/log`,
      { signal }
    );
  },
  async downloadConnectorRunLog(connectorId, runId, signal) {
    const res = await apiFetch(
      `/api/connectors/${encodeURIComponent(connectorId)}/runs/${encodeURIComponent(runId)}/log?format=text`,
      { signal }
    );
    if (!res.ok) {
      const json = await res.json().catch(() => null);
      const denied = deniedFor(res.status, json);
      if (denied) throw denied;
      const kind = res.status === 404 ? "not_found" : res.status >= 500 ? "unavailable" : "invalid_request";
      throw new ServiceError(kind, json?.error ?? `Failed (${res.status})`, res.status);
    }
    return res.text();
  },
  resumeConnector(connectorId, signal) {
    return postJson<ResumeConnectorResponse>(
      `/api/connectors/${encodeURIComponent(connectorId)}/resume`,
      undefined,
      signal
    );
  },
  pauseConnector(connectorId, signal) {
    return postJson<PauseConnectorResponse>(
      `/api/connectors/${encodeURIComponent(connectorId)}/pause`,
      undefined,
      signal
    );
  },
  restartCapture(connectorId, signal) {
    return postJson<RestartCaptureResponse>(
      `/api/connectors/${encodeURIComponent(connectorId)}/change-capture/restart`,
      undefined,
      signal
    );
  },
  getChangeCapture(connectorId, signal) {
    return getJson<ChangeCaptureState>(
      `/api/connectors/${encodeURIComponent(connectorId)}/change-capture`,
      { signal }
    );
  },
  setLagLimit(connectorId, minutes, signal) {
    return putJson<LagLimitResponse>(
      `/api/connectors/${encodeURIComponent(connectorId)}/lag-limit`,
      { minutes },
      signal
    );
  },
  listProbeHistory(id, limit, signal) {
    const query = limit === undefined ? "" : `?limit=${encodeURIComponent(limit)}`;
    return getJson<ProbeHistoryResponse>(
      `/api/connectors/${encodeURIComponent(id)}/probe-history${query}`,
      { signal }
    );
  },
  rotateSecret(id, body: RotateConnectorSecretRequest, signal) {
    return putJson<RotateConnectorSecretResponse>(
      `/api/connectors/${encodeURIComponent(id)}/secret`,
      body,
      signal
    );
  },
  setCredential(id, body: SetConnectorCredentialRequest, signal) {
    return putJson<SetConnectorCredentialResponse>(
      `/api/connectors/${encodeURIComponent(id)}/credential`,
      body,
      signal
    );
  },
  updateConnector(id, input: UpdateConnectorInput, signal) {
    return sendJson<Connector>("PATCH", `/api/connectors/${encodeURIComponent(id)}`, input, signal);
  },
  listSchemaChanges(id, signal) {
    return getJson<SchemaChangeList>(`/api/connectors/${encodeURIComponent(id)}/schema-changes`, { signal });
  },
  approveSchemaChanges(id, body: ApproveSchemaChangeRequest, signal) {
    return postJson<ApproveSchemaChangeResponse>(
      `/api/connectors/${encodeURIComponent(id)}/schema-changes/approve`,
      body,
      signal
    );
  },
  async deleteConnector(id, options, signal) {
    const query = options?.force ? "?force=true" : "";
    const res = await apiFetch(`/api/connectors/${encodeURIComponent(id)}${query}`, {
      method: "DELETE",
      signal,
    });
    if (!res.ok) {
      const json = await res.json().catch(() => null);
      const denied = deniedFor(res.status, json);
      if (denied) throw denied;
      // A 409 (pipelines still depend on it, or a CDC slot could not be
      // dropped) keeps its status on the error; the message says which.
      const kind =
        res.status === 404
          ? "not_found"
          : res.status >= 500
            ? "unavailable"
            : "invalid_request";
      throw new ServiceError(kind, json?.error ?? `Failed (${res.status})`, res.status);
    }
  },
  async assignTenant(id, tenantId, signal) {
    await putJson<null>(`/api/connectors/${encodeURIComponent(id)}/tenant`, { tenantId }, signal);
  },
};
