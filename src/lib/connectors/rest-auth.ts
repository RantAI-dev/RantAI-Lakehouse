/**
 * The one shape rule for a REST `api_key` dial's header name, shared by the
 * create and edit wizards so both hold the Next button for the same reason.
 *
 * QA `LH-SEC-15-02` (`SEC-99`): an empty header name was accepted by the form
 * and stored; the connection test then failed in 0 ms as "connection failed"
 * with no connection made, which reads like a network fault. The server
 * refuses it at save time now (`ingest_spec::is_http_header_name`); this is
 * the same rule at the point the person types it.
 *
 * The placeholder on the field is an example, never a value: the dial starts
 * with `header: ""` and this check keeps Next disabled until something is
 * typed.
 */

/** Longest header name the API accepts (`ingest_spec`). */
const MAX_HEADER_NAME_LEN = 256

/** RFC 9110 `token`: the characters an HTTP field name may use. */
const HTTP_TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/

/**
 * The problem with `dial`'s REST `api_key` header name, or `null` when there
 * is none. `null` for every other adapter and every other auth type: the
 * field does not exist there.
 */
export function apiKeyHeaderProblem(
  adapter: string | null,
  dial: Record<string, unknown> | null
): string | null {
  if (adapter !== "rest") return null
  const auth = dial?.auth as { type?: unknown; header?: unknown } | undefined
  if (auth?.type !== "api_key") return null
  const header = typeof auth.header === "string" ? auth.header : ""
  if (header === "") return "Header name is required: name the header your API expects, such as X-API-Key."
  if (header.length > MAX_HEADER_NAME_LEN || !HTTP_TOKEN.test(header)) {
    return "That is not a valid HTTP header name: use letters, digits or !#$%&'*+-.^_`|~."
  }
  return null
}
