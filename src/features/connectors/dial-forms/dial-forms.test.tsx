import { cleanup, fireEvent, render, screen } from "@testing-library/react"
import { describe, expect, it, mock } from "bun:test"
import { chooseOption } from "@/components/patterns/select-field.testing"
import { SqlDialForm } from "./sql-dial-form"
import { OracleDialForm } from "./oracle-dial-form"
import { RestDialForm } from "./rest-dial-form"
import { CdcDialForm } from "./cdc-dial-form"
import { CdcMongoDialForm } from "./cdc-mongo-dial-form"
import { DialFormFor, hostFromDial } from "../connector-form-parts"
import { connectionReviewItems } from "../connector-review"
import { finderKind } from "../table-finder"
import { FilesDialForm } from "./files-dial-form"
import { credentialProblems, credentialSlotsFor, driverForType } from "../connector-form-parts"
import type { RestDial } from "@/services/contracts/connectors"

describe("dial forms", () => {
  it("SqlDialForm renders host/port/database/user as plain inputs, no secret picker for user", () => {
    render(<SqlDialForm value={null} onChange={mock()} />)
    expect(screen.getByLabelText("Host")).toBeDefined()
    expect(screen.getByLabelText("User")).toHaveProperty("type", "text")
  })
  it("SqlDialForm starts on the driver the type implies, with its port, and does not ask for it", () => {
    render(<SqlDialForm value={null} onChange={mock()} driver="mysql" />)
    expect(screen.queryByLabelText("Driver")).toBeNull()
    expect((screen.getByLabelText("Port") as HTMLInputElement).value).toBe("3306")
  })
  it("SqlDialForm shows the driver select again when a stored dial disagrees with the type", () => {
    render(
      <SqlDialForm
        value={{ driver: "postgres", host: "h", port: 5432, database: "d", user: "u", sslMode: null }}
        onChange={mock()}
        driver="mysql"
      />
    )
    // WEB-9 D5: the control is a combobox now, so its shown label is what the
    // old assertion read as the select's value.
    expect(
      screen.getByLabelText("Driver").querySelector('[data-slot="select-value"]')?.textContent
    ).toBe("PostgreSQL")
  })
  it("CdcDialForm starts on the implied driver's port", () => {
    render(<CdcDialForm value={null} onChange={mock()} driver="mssql" />)
    expect(screen.queryByLabelText("Driver")).toBeNull()
    expect((screen.getByLabelText("Port") as HTMLInputElement).value).toBe("1433")
  })
  it("CdcDialForm shows the slot and publication for PostgreSQL only and sends no server id", () => {
    const onChange = mock()
    render(<CdcDialForm value={null} onChange={onChange} driver="postgres" />)
    expect(screen.getByLabelText("Replication slot name")).toBeDefined()
    expect(screen.getByLabelText("Publication name")).toBeDefined()
    expect(screen.queryByLabelText("Server id")).toBeNull()
    fireEvent.change(screen.getByLabelText("Host"), { target: { value: "h" } })
    const sent = onChange.mock.calls[0][0] as Record<string, unknown>
    expect(sent).toMatchObject({ slotName: "", publicationName: "" })
    expect("serverId" in sent).toBe(false)
  })
  it("CdcDialForm asks MySQL for a server id, empty by default, and sends no slot or publication", () => {
    const onChange = mock()
    render(<CdcDialForm value={null} onChange={onChange} driver="mysql" />)
    expect(screen.queryByLabelText("Replication slot name")).toBeNull()
    expect(screen.queryByLabelText("Publication name")).toBeNull()
    expect((screen.getByLabelText("Server id") as HTMLInputElement).value).toBe("")
    expect(screen.getByText(/no other MySQL replica uses/)).toBeDefined()
    fireEvent.change(screen.getByLabelText("Host"), { target: { value: "h" } })
    const empty = onChange.mock.calls[0][0] as Record<string, unknown>
    expect("serverId" in empty).toBe(false)
    expect("slotName" in empty).toBe(false)
    expect("publicationName" in empty).toBe(false)
    fireEvent.change(screen.getByLabelText("Server id"), { target: { value: "5400" } })
    expect(onChange.mock.calls[1][0]).toMatchObject({ serverId: 5400 })
  })
  it("CdcDialForm sends the TLS mode as require by default, for every driver (SRC-4 S3 review SHOULD-FIX 1)", () => {
    for (const driver of ["postgres", "mysql", "mssql"] as const) {
      const onChange = mock()
      const { unmount } = render(<CdcDialForm value={null} onChange={onChange} driver={driver} />)
      expect(
        screen.getByLabelText("TLS mode").querySelector('[data-slot="select-value"]')?.textContent
      ).toBe("Require (encrypted, certificate not checked)")
      fireEvent.change(screen.getByLabelText("Host"), { target: { value: "h" } })
      expect(onChange.mock.calls[0][0]).toMatchObject({ sslMode: "require" })
      unmount()
    }
  })
  it("CdcDialForm keeps a chosen TLS mode on edit and labels disable as not encrypted", () => {
    const onChange = mock()
    render(
      <CdcDialForm
        value={{ driver: "mssql", host: "h", port: 1433, database: "d", user: "u", sslMode: "verify-full" }}
        onChange={onChange}
        driver="mssql"
      />
    )
    expect(
      screen.getByLabelText("TLS mode").querySelector('[data-slot="select-value"]')?.textContent
    ).toBe("Verify CA and host name")
    // WEB-9 D5: the options live in the opened list now, as a person sees
    // them; the label is what the native option's text said.
    fireEvent.click(screen.getByLabelText("TLS mode"))
    expect(screen.getByRole("option", { name: "Disable (not encrypted)" })).toBeDefined()
    expect(screen.getByText(/Verify CA also checks the host name/)).toBeDefined()
    fireEvent.change(screen.getByLabelText("Host"), { target: { value: "h2" } })
    expect(onChange.mock.calls[0][0]).toMatchObject({ host: "h2", sslMode: "verify-full" })
    chooseOption(screen.getByLabelText("TLS mode"), "Disable (not encrypted)")
    expect(onChange.mock.calls[1][0]).toMatchObject({ sslMode: "disable" })
  })
  it("CdcDialForm for Oracle asks for the container database and a PDB, offers two TLS modes, and sends only pdbName of the extras (SRC-4 slice 6)", () => {
    const onChange = mock()
    render(<CdcDialForm value={null} onChange={onChange} driver="oracle" />)
    expect((screen.getByLabelText("Port") as HTMLInputElement).value).toBe("1521")
    expect(screen.getByLabelText("Container database (service name)")).toBeDefined()
    for (const label of ["Replication slot name", "Publication name", "Server id"]) {
      expect(screen.queryByLabelText(label)).toBeNull()
    }
    // Only the two modes Oracle's driver can honour: no certificate checking (SRC-37).
    // WEB-9 D5: the list is read open, as a person sees it; the labels are
    // what used to be read from `HTMLSelectElement.options`' values.
    fireEvent.click(screen.getByLabelText("TLS mode"))
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual([
      "Require (native network encryption, server not authenticated)",
      "Disable (not encrypted)",
    ])
    expect(screen.getByRole("option", { name: "Disable (not encrypted)" })).toBeDefined()
    expect(screen.getByText(/cannot check the server's certificate/)).toBeDefined()
    fireEvent.change(screen.getByLabelText("Host"), { target: { value: "h" } })
    const bare = onChange.mock.calls[0][0] as Record<string, unknown>
    expect("pdbName" in bare).toBe(false)
    expect(bare.sslMode).toBe("require")
    fireEvent.change(screen.getByLabelText("PDB name"), { target: { value: "FREEPDB1" } })
    expect(onChange.mock.calls[1][0]).toMatchObject({ driver: "oracle", pdbName: "FREEPDB1" })
  })
  it("CdcDialForm drops a PDB name for every other driver", () => {
    const onChange = mock()
    render(
      <CdcDialForm
        value={{ driver: "mssql", host: "h", port: 1433, database: "d", user: "u", pdbName: "X" }}
        onChange={onChange}
        driver="mssql"
      />
    )
    expect(screen.queryByLabelText("PDB name")).toBeNull()
    fireEvent.change(screen.getByLabelText("Host"), { target: { value: "h2" } })
    expect("pdbName" in (onChange.mock.calls[0][0] as Record<string, unknown>)).toBe(false)
  })
  it("the review of an Oracle change-capture dial says what the encryption is and is not", () => {
    const dial = { driver: "oracle", host: "h", port: 1521, database: "FREE", pdbName: "FREEPDB1", user: "u", sslMode: "require" }
    const items = connectionReviewItems("cdc", dial)
    expect(items.find((i) => i.label === "PDB")?.value).toBe("FREEPDB1")
    expect(items.find((i) => i.label === "Encryption")?.value).toMatch(/server is not authenticated/)
    expect(connectionReviewItems("cdc", { ...dial, sslMode: "disable" }).find((i) => i.label === "Encryption")?.value).toBe(
      "Not encrypted"
    )
  })
  it("Oracle change capture lists nothing: its tables are typed by hand", () => {
    expect(finderKind("cdc", { driver: "oracle" })).toBeNull()
  })
  it("CdcDialForm shows nothing of the three for SQL Server", () => {
    const onChange = mock()
    render(<CdcDialForm value={null} onChange={onChange} driver="mssql" />)
    for (const label of ["Replication slot name", "Publication name", "Server id"]) {
      expect(screen.queryByLabelText(label)).toBeNull()
    }
    fireEvent.change(screen.getByLabelText("Host"), { target: { value: "h" } })
    const sent = onChange.mock.calls[0][0] as Record<string, unknown>
    for (const key of ["slotName", "publicationName", "serverId"]) expect(key in sent).toBe(false)
  })
  it("CdcMongoDialForm asks for one host, a replica set, a database and a user, with nothing invented", () => {
    const onChange = mock()
    render(<CdcMongoDialForm value={null} onChange={onChange} />)
    expect((screen.getByLabelText("Host (host:port)") as HTMLInputElement).value).toBe("")
    expect((screen.getByLabelText("Replica set name") as HTMLInputElement).value).toBe("")
    expect(screen.getByText(/name in the server.s replica set configuration/)).toBeDefined()
    // None of the SQL or other change-capture fields.
    for (const label of ["Host", "Port", "Replication slot name", "Publication name", "Server id", "Driver"]) {
      expect(screen.queryByLabelText(label)).toBeNull()
    }
    fireEvent.change(screen.getByLabelText("Replica set name"), { target: { value: "rs0" } })
    const sent = onChange.mock.calls[0][0] as Record<string, unknown>
    // SRC-57: the TLS mode is always sent, `require` until a person chooses another.
    expect(sent).toEqual({ driver: "mongodb", hosts: [""], database: "", user: "", replicaSet: "rs0", sslMode: "require" })
  })
  it("CdcMongoDialForm shows the TLS choice, sends the chosen mode and keeps a stored one (SRC-57)", () => {
    const stored = { driver: "mongodb" as const, hosts: ["a:27017"], database: "d", user: "u", replicaSet: "rs0" }
    const onChange = mock()
    render(<CdcMongoDialForm value={{ ...stored, sslMode: "disable" }} onChange={onChange} />)
    expect(screen.getByLabelText("TLS mode").textContent).toContain("Disable (not encrypted)")
    expect(screen.getByText(/checks the certificate against the capture worker.s trust store/)).toBeDefined()
    fireEvent.change(screen.getByLabelText("Database"), { target: { value: "sales" } })
    expect(onChange.mock.calls[0][0]).toMatchObject({ database: "sales", sslMode: "disable" })
    chooseOption(screen.getByLabelText("TLS mode"), "Verify CA")
    expect(onChange.mock.calls[1][0]).toMatchObject({ sslMode: "verify-ca" })
    cleanup()
    render(<CdcMongoDialForm value={{ ...stored, sslMode: "prefer" }} onChange={mock()} />)
    expect(screen.getByLabelText("TLS mode").textContent).toContain("prefer")
  })
  it("CdcMongoDialForm has a single host field, no way to add or remove one, and sends a one-entry list (review BLOCKER 1)", () => {
    const onChange = mock()
    const value = { driver: "mongodb" as const, hosts: ["a:27017"], database: "d", user: "u", replicaSet: "rs0" }
    render(<CdcMongoDialForm value={value} onChange={onChange} />)
    expect(screen.queryByText("Add host")).toBeNull()
    expect(screen.queryByText("Remove")).toBeNull()
    fireEvent.change(screen.getByLabelText("Host (host:port)"), { target: { value: "c:27018" } })
    expect(onChange.mock.calls[0][0]).toMatchObject({ hosts: ["c:27018"] })
  })
  it("MongoDB CDC takes its own form, a host from its first seed, the collection finder and a review of its seeds", () => {
    const { container } = render(
      <DialFormFor adapter="cdc" typeName="MongoDB CDC" dial={null} onChange={mock()} />
    )
    expect(container.querySelector("#cdc-mongo-dial-replica-set")).not.toBeNull()
    expect(container.querySelector("#cdc-dial-host")).toBeNull()
    const dial = { driver: "mongodb", hosts: ["a:27017"], database: "d", user: "u", replicaSet: "rs0" }
    expect(hostFromDial("cdc", dial)).toBe("a:27017")
    expect(finderKind("cdc", dial)).toBe("mongodb")
    // The other change-capture drivers keep theirs.
    expect(finderKind("cdc", { driver: "postgres" } as never)).toBe("sql")
    expect(hostFromDial("cdc", { host: "h" })).toBe("h")
    const labels = connectionReviewItems("cdc", dial).map((i) => [i.label, i.value])
    expect(labels).toEqual([
      ["Hosts", "a:27017"],
      ["Replica set", "rs0"],
      ["Database", "d"],
      ["User", "u"],
    ])
    // The relational types still get the relational form.
    const sql = render(<DialFormFor adapter="cdc" typeName="MySQL CDC" dial={null} onChange={mock()} />)
    expect(sql.container.querySelector("#cdc-dial-host")).not.toBeNull()
  })
  it("FilesDialForm offers no SFTP choice and keeps emitting protocol s3 (SRC-6 F8)", () => {
    const onChange = mock()
    render(<FilesDialForm value={null} onChange={onChange} />)
    expect(screen.queryByText("SFTP")).toBeNull()
    expect(screen.queryByRole("option", { name: "SFTP" })).toBeNull()
    expect(screen.getByText("S3-compatible")).toBeDefined()
    fireEvent.change(screen.getByLabelText("Bucket / root"), { target: { value: "b" } })
    expect(onChange.mock.calls[0][0]).toMatchObject({ protocol: "s3", bucket: "b" })
  })
  it("FilesDialForm names the protocol text by its Protocol label (SRC-6 slice A review, SHOULD-FIX 1)", () => {
    render(<FilesDialForm value={null} onChange={mock()} />)
    expect(screen.getByLabelText("Protocol").textContent).toBe("S3-compatible")
  })
  it("FilesDialForm labels the endpoint and says why it is needed (SRC-6 D3)", () => {
    render(<FilesDialForm value={null} onChange={mock()} />)
    expect(screen.getByLabelText("Endpoint")).toBeDefined()
    expect(screen.getByText("Needed to test the connection. Leave empty for AWS S3.")).toBeDefined()
  })
  it("FilesDialForm still renders a stored dial whose protocol is sftp, as plain text", () => {
    render(
      <FilesDialForm
        value={{ protocol: "sftp", endpoint: null, bucket: "root", prefix: null, format: "csv", region: null }}
        onChange={mock()}
      />
    )
    expect(screen.getByText("sftp")).toBeDefined()
    expect((screen.getByLabelText("Bucket / root") as HTMLInputElement).value).toBe("root")
  })
  it("driverForType maps type names, CDC variants included", () => {
    expect(driverForType("MariaDB")).toBe("mysql")
    expect(driverForType("SQL Server CDC")).toBe("mssql")
    expect(driverForType("Oracle")).toBeUndefined()
    expect(driverForType("Oracle CDC")).toBe("oracle")
  })
  it("credentialSlotsFor mirrors secret_field_names: one slot per field the adapter reads", () => {
    const slots = (adapter: string, auth?: string) => {
      const { primary, secondary } = credentialSlotsFor(adapter, auth ? { auth: { type: auth } } : null)
      return [primary.label, secondary?.label ?? null]
    }
    expect(slots("sql")).toEqual(["Password", null])
    expect(slots("files")).toEqual(["Access key ID", "Secret access key"])
    expect(slots("sftp", "public_key")).toEqual(["Private key", null])
    expect(slots("rest", "api_key")).toEqual(["API key", null])
    expect(slots("rest", "bearer")).toEqual(["Bearer token", null])
    expect(slots("rest", "basic")).toEqual(["Username", "Password"])
    expect(slots("rest", "oauth2_client_credentials")).toEqual(["Client ID", "Client secret"])
    // SRC-12 part C: the client secret is typed; the refresh token comes from signing in.
    expect(slots("rest", "oauth2_authorization_code")).toEqual(["Client secret", "Refresh token"])
    expect(slots("sheets")).toEqual(["Service account JSON", null])
    // Two slots never share a kind: each kind names its own stored file.
    const pair = credentialSlotsFor("rest", { auth: { type: "basic" } })
    expect(pair.primary.kind).not.toBe(pair.secondary?.kind)
  })
  it("RestDialForm renders an auth-type selector with all five types", () => {
    render(<RestDialForm value={null} onChange={mock()} />)
    // WEB-9 D5: the list is read open; each option's text is the API's word,
    // which is what the old assertion read as the select's values.
    fireEvent.click(screen.getByLabelText("Auth type"))
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual([
      "api_key",
      "bearer",
      "oauth2_client_credentials",
      "oauth2_authorization_code",
      "basic",
    ])
  })
  it("RestDialForm starts the authorization-code auth with empty addresses and no scopes (SRC-12 part C)", () => {
    const onChange = mock()
    render(<RestDialForm value={null} onChange={onChange} />)
    chooseOption(screen.getByLabelText("Auth type"), "oauth2_authorization_code")
    expect(onChange.mock.calls[0][0].auth).toEqual({
      type: "oauth2_authorization_code",
      clientId: "",
      authorizeUrl: "",
      tokenUrl: "",
      scopes: [],
    })
  })
  describe("OAuth authorization code (SRC-12 part C)", () => {
    const CODE_DIAL: RestDial = {
      baseUrl: "https://api.example.com",
      auth: {
        type: "oauth2_authorization_code",
        clientId: "app-1",
        authorizeUrl: "https://login.example.com/authorize",
        tokenUrl: "https://login.example.com/token",
        revocationUrl: "https://login.example.com/revoke",
        scopes: ["read", "offline_access"],
      },
      pagination: { type: "none" },
      endpoints: [{ path: "/items", recordsPath: null }],
    }

    it("shows the stored addresses, client id and scopes", () => {
      render(<RestDialForm value={CODE_DIAL} onChange={mock()} />)
      expect((screen.getByLabelText("Client ID") as HTMLInputElement).value).toBe("app-1")
      expect((screen.getByLabelText("Sign-in URL") as HTMLInputElement).value).toBe(
        "https://login.example.com/authorize"
      )
      expect((screen.getByLabelText("Token URL") as HTMLInputElement).value).toBe("https://login.example.com/token")
      expect((screen.getByLabelText("Revocation URL (optional)") as HTMLInputElement).value).toBe(
        "https://login.example.com/revoke"
      )
      expect((screen.getByLabelText("Scopes") as HTMLInputElement).value).toBe("read offline_access")
    })

    it("emits scopes as a list, keeps a trailing space while typing, and drops an emptied revocation address", () => {
      const onChange = mock()
      render(<RestDialForm value={CODE_DIAL} onChange={onChange} />)
      const scopes = screen.getByLabelText("Scopes") as HTMLInputElement
      fireEvent.change(scopes, { target: { value: "read " } })
      expect(onChange.mock.calls[0][0].auth.scopes).toEqual(["read"])
      expect(scopes.value).toBe("read ")
      fireEvent.change(screen.getByLabelText("Revocation URL (optional)"), { target: { value: "" } })
      expect("revocationUrl" in onChange.mock.calls[1][0].auth).toBe(false)
    })

    it("says what signing out cannot do when there is no revocation address", () => {
      render(<RestDialForm value={CODE_DIAL} onChange={mock()} />)
      expect(screen.getByText(/the token stays valid\s+there until it expires/)).toBeDefined()
    })

    it("shows the callback address to copy, or says the operator has not set it", () => {
      const { unmount } = render(
        <RestDialForm value={CODE_DIAL} onChange={mock()} oauthCallbackUrl="https://console.test/api/connectors/oauth/callback" />
      )
      expect(screen.getByText("https://console.test/api/connectors/oauth/callback")).toBeDefined()
      unmount()
      render(<RestDialForm value={CODE_DIAL} onChange={mock()} oauthCallbackUrl={null} />)
      expect(screen.getByText(/CONNECTOR_OAUTH_REDIRECT_URI/)).toBeDefined()
    })

    it("asks for the client secret only: the refresh token slot is never a typed field", () => {
      const slots = credentialSlotsFor("rest", CODE_DIAL as unknown as Record<string, unknown>)
      expect(slots.primary).toMatchObject({ kind: "secret_key", label: "Client secret" })
      expect(slots.secondary).toMatchObject({ kind: "token", signIn: true })
      // With the secret typed, nothing is wrong; with it blank, the secret is required.
      expect(
        credentialProblems({ noCredential: false, optional: false, slots, primaryValue: "s3cret", secondaryValue: "" })
      ).toEqual({ primary: null, secondary: null })
      const blank = credentialProblems({ noCredential: false, optional: false, slots, primaryValue: "", secondaryValue: "" })
      expect(blank.primary).not.toBeNull()
      expect(blank.secondary).toBeNull()
      // On the edit page a blank form keeps what is stored.
      expect(
        credentialProblems({ noCredential: false, optional: true, slots, primaryValue: "", secondaryValue: "" })
      ).toEqual({ primary: null, secondary: null })
    })
  })
})

const sqlDial = (over: { sslMode?: string | null } = {}) => ({
  driver: "postgres" as const,
  host: "h",
  port: 5432,
  database: "d",
  user: "u",
  sslMode: null,
  ...over,
})

describe("the SSL mode fields (WEB-8 D8; S2 review round 1, B1)", () => {
  it("SqlDialForm's SSL mode stays free text because no batch loader for its drivers reads it", () => {
    render(<SqlDialForm value={sqlDial()} onChange={mock()} driver="postgres" />)
    const field = screen.getByLabelText("SSL mode (optional)") as HTMLInputElement
    // WEB-8 S2 review round 1, B1: the change-capture modes were offered here
    // with labels the batch loaders do not honour, so the field is the text
    // input the API's `SqlDial::ssl_mode: Option<String>` takes.
    expect(field.tagName).toBe("INPUT")
    expect(field.value).toBe("")
    expect(screen.getByText(/do not\s+read this value/)).toBeDefined()
  })

  it("SqlDialForm sends the mode as typed, and null when the field is cleared", () => {
    const onChange = mock()
    const { rerender } = render(<SqlDialForm value={sqlDial()} onChange={onChange} driver="postgres" />)
    fireEvent.change(screen.getByLabelText("SSL mode (optional)"), { target: { value: "verify-full" } })
    expect(onChange.mock.calls.at(-1)?.[0]).toMatchObject({ sslMode: "verify-full" })

    rerender(<SqlDialForm value={sqlDial({ sslMode: "require" })} onChange={onChange} driver="postgres" />)
    fireEvent.change(screen.getByLabelText("SSL mode (optional)"), { target: { value: "" } })
    expect(onChange.mock.calls.at(-1)?.[0]).toMatchObject({ sslMode: null })
  })

  it("SqlDialForm shows the stored mode and keeps it untouched", () => {
    render(<SqlDialForm value={sqlDial({ sslMode: "prefer" })} onChange={mock()} driver="postgres" />)
    expect((screen.getByLabelText("SSL mode (optional)") as HTMLInputElement).value).toBe("prefer")
  })

  it("OracleDialForm offers only the two modes its driver can honour, plus Default", async () => {
    const onChange = mock()
    render(<OracleDialForm value={null} onChange={onChange} />)
    const trigger = screen.getByRole("combobox", { name: "SSL mode (optional)" })
    expect(trigger.textContent).toContain("Default (no mode sent)")
    fireEvent.click(trigger)
    expect(screen.getAllByRole("option").map((o) => o.textContent)).toEqual([
      "Default (no mode sent)",
      "Require (native network encryption, server not authenticated)",
      "Disable (not encrypted)",
    ])
  })
})
