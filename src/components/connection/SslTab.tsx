import type { ConnectionConfig, SslMode, TlsFiles } from "@/lib/types";

import { FileField, Hint, PEM_FILTERS, Row, Segmented, Toggle } from "./formBits";
import type { Secret } from "./SshTab";
import { Input } from "@/components/ui/input";
import { tr } from "@/i18n";

/** PostgreSQL sslmode names. */
const PG_MODES: { value: SslMode; label: string }[] = [
  { value: "disable", label: "disable" },
  { value: "prefer", label: "prefer" },
  { value: "require", label: "require" },
  { value: "verify-ca", label: "verify-ca" },
  { value: "verify-full", label: "verify-full" },
];

/** MySQL ssl-mode names for the same settings. */
const MYSQL_MODES: { value: SslMode; label: string }[] = [
  { value: "disable", label: "DISABLED" },
  { value: "prefer", label: "PREFERRED" },
  { value: "require", label: "REQUIRED" },
  { value: "verify-ca", label: "VERIFY_CA" },
  { value: "verify-full", label: "VERIFY_IDENTITY" },
];

const MODE_TEXT: Record<SslMode, string> = {
  get disable() { return tr("conn.noEncryption"); },
  get prefer() { return tr("conn.encryptsIfServerSupportsOtherwise"); },
  get require() { return tr("conn.alwaysEncryptsButDoesntVerify"); },
  get "verify-ca"() { return tr("conn.alwaysEncryptsChecksCertificateSigne"); },
  get "verify-full"() { return tr("conn.alwaysEncryptsChecksCAHost"); },
};

/** TLS turned on for MongoDB / Redis (verify-full, or require = no verification). */
export function tlsOn(cfg: ConnectionConfig) {
  return cfg.sslMode === "require" || cfg.sslMode === "verify-ca" || cfg.sslMode === "verify-full";
}

/** A "skip certificate verification" option is on (red warning; extra confirmation for prod). */
export function skipsVerification(cfg: ConnectionConfig) {
  return (cfg.kind === "mongodb" || cfg.kind === "redis") && cfg.sslMode === "require";
}

/** Whether the settings need a client key passphrase field. */
function hasClientKey(t: TlsFiles) {
  return !!(t.certFile || t.keyFile);
}

export function SslTab({
  cfg,
  update,
  editing,
  passphrase,
  setPassphrase,
}: {
  cfg: ConnectionConfig;
  update: (p: Partial<ConnectionConfig>) => void;
  editing: boolean;
  passphrase: Secret;
  setPassphrase: (s: Secret) => void;
}) {
  const files: TlsFiles = cfg.tls ?? {};
  const setFiles = (p: Partial<TlsFiles>) => {
    const next = { ...files, ...p };
    const empty = !next.caFile && !next.certFile && !next.keyFile;
    update({ tls: empty ? null : next });
  };
  const sql = cfg.kind === "postgres" || cfg.kind === "mysql";
  const mode: SslMode = cfg.sslMode ?? (cfg.kind === "postgres" ? "prefer" : "disable");
  const on = sql ? mode !== "disable" : tlsOn(cfg);
  const verifies = mode === "verify-ca" || mode === "verify-full";
  const viaTunnel = !!cfg.ssh?.enabled;
  const host = cfg.uri ? tr("conn.hostConnectionString") : cfg.host || "localhost";

  const passphraseRow = hasClientKey(files) && (
    <Row label={tr("conn.privateKeyPassphrase")}>
      <Input
        type="password"
        value={passphrase.value}
        placeholder={editing && !passphrase.touched ? tr("conn.leaveEmptyKeep") : tr("conn.leaveEmptyIfKeyIsnt")}
        onChange={(e) => setPassphrase({ value: e.target.value, touched: true })}
      />
    </Row>
  );

  return (
    <div className="grid grid-cols-[92px_1fr] items-center gap-x-3 gap-y-2.5">
      {sql ? (
        <>
          <Row label={cfg.kind === "mysql" ? "ssl-mode" : "sslmode"}>
            <Segmented<SslMode>
              small
              value={mode}
              onChange={(sslMode) => update({ sslMode })}
              options={cfg.kind === "mysql" ? MYSQL_MODES : PG_MODES}
            />
          </Row>
          <span />
          <Hint tone={mode === "require" || mode === "prefer" ? "warning" : "muted"}>{MODE_TEXT[mode]}</Hint>
        </>
      ) : (
        <>
          <Row label={cfg.kind === "redis" ? "TLS (rediss)" : "TLS"}>
            <div className="flex items-center gap-2.5">
              <Toggle
                checked={on}
                onChange={(v) => update({ sslMode: v ? "verify-full" : "disable" })}
                label={tr("conn.useTLS")}
              />
              <span className="text-xs text-muted-foreground">
                {!on ? tr("conn.noEncryptionOption") : skipsVerification(cfg) ? tr("conn.encryptedCertificateNotVerified") : tr("conn.encryptedServerCertificateVerified")}
                {cfg.kind === "redis" && tr("conn.redisTLSOftenRunsOwn")}
              </span>
            </div>
          </Row>
          {on && (
            <>
              <span />
              <div className="flex flex-col gap-1">
                <label className="flex w-fit items-center gap-1.5 text-xs font-medium text-destructive">
                  <input
                    type="checkbox"
                    checked={cfg.sslMode === "require"}
                    onChange={(e) => update({ sslMode: e.target.checked ? "require" : "verify-full" })}
                    className="accent-[var(--prod)]"
                  />
                  {cfg.kind === "mongodb" ? tr("conn.allowInvalidCertificatesTlsAllowInva") : tr("conn.skipCertificateVerification")}
                </label>
                {cfg.sslMode === "require" && (
                  <Hint tone="danger">
                    {tr("conn.dangerousServerCertificateIsntVerifi")}</Hint>
                )}
              </div>
            </>
          )}
          {cfg.kind === "mongodb" && cfg.uri && (
            <>
              <span />
              <Hint>{tr("conn.tlsTrueConnectionStringAlso")}</Hint>
            </>
          )}
        </>
      )}

      {on && (
        <>
          <div className="col-span-2 my-0.5 h-px bg-border" />
          <Row label={tr("conn.caCertificate")}>
            <FileField
              value={files.caFile}
              onChange={(caFile) => setFiles({ caFile })}
              placeholder={verifies || !sql ? tr("conn.emptyBuiltPublicRootCertificates") : tr("conn.onlyUsedWhenVerifying")}
              title={tr("conn.chooseCACertificatePEM")}
              filters={PEM_FILTERS}
            />
          </Row>
          {cfg.kind === "mongodb" ? (
            <Row label={tr("conn.clientCertificate")}>
              <FileField
                value={files.certFile}
                onChange={(certFile) => setFiles({ certFile, keyFile: null })}
                placeholder={tr("conn.certificatePrivateKeyOnePEM")}
                title={tr("conn.chooseClientCertificatePrivateKey")}
                filters={PEM_FILTERS}
              />
            </Row>
          ) : (
            <>
              <Row label={tr("conn.clientCertificate")}>
                <FileField
                  value={files.certFile}
                  onChange={(certFile) => setFiles({ certFile })}
                  placeholder={tr("conn.onlyNeededWhenServerRequires")}
                  title={tr("conn.chooseClientCertificatePEM")}
                  filters={PEM_FILTERS}
                />
              </Row>
              <Row label={tr("conn.clientPrivateKey")}>
                <FileField
                  value={files.keyFile}
                  onChange={(keyFile) => setFiles({ keyFile })}
                  placeholder={tr("conn.privateKeyPairsClientCertificate")}
                  title={tr("conn.chooseClientPrivateKeyPEM")}
                  filters={PEM_FILTERS}
                />
              </Row>
            </>
          )}
          {passphraseRow}
          <span />
          <Hint>{tr("conn.onlyFilePathsSavedFiles")}</Hint>
          {viaTunnel && (
            <>
              <span />
              <Hint>{tr("conn.throughSSHTunnelCertificateChecked", { host })}</Hint>
            </>
          )}
        </>
      )}
    </div>
  );
}
