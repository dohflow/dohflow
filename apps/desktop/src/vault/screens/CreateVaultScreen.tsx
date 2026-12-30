import { useState, type FormEvent } from "react";
import { Lock, ShieldCheck } from "lucide-react";

import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
} from "@/components/ui/card";
import { describeIpcError, useVault } from "@/vault/useVault";
import { RestoreFromBackup } from "@/backup/RestoreFromBackup";
import { systemBackupDisclosure } from "@/backup/systemBackupDisclosure";
import { useBuildInfo } from "@/settings/BuildBadge";
import { PasswordStrengthMeter } from "@/vault/PasswordStrengthMeter";
import { NoResetWarning } from "./NoResetWarning";
import { Screen } from "./Screen";

const MIN_LENGTH = 8;

const BASE_CURRENCIES = [
  { value: "USD", label: "US Dollar (USD)" },
  { value: "EUR", label: "Euro (EUR)" },
];

export function CreateVaultScreen() {
  const { createVault } = useVault();
  // Set only by a host whose system backups include the encrypted vault (personal-cfo-i93n3.9).
  const systemBackupDevice = useBuildInfo()?.system_backup_device ?? null;
  const [password, setPassword] = useState("");
  const [confirm, setConfirm] = useState("");
  const [baseCurrency, setBaseCurrency] = useState("USD");
  const [acknowledged, setAcknowledged] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);

  const tooShort = password.length > 0 && password.length < MIN_LENGTH;
  const mismatch = confirm.length > 0 && confirm !== password;
  const canSubmit =
    password.length >= MIN_LENGTH &&
    password === confirm &&
    acknowledged &&
    !submitting;

  async function onSubmit(event: FormEvent) {
    event.preventDefault();
    if (!canSubmit) return;
    setSubmitting(true);
    setError(null);
    const failure = await createVault(password, baseCurrency);
    if (failure) {
      setError(describeIpcError(failure));
      setSubmitting(false);
    }
    // On success the provider status flips to Unlocked and the router replaces
    // this screen, so there is nothing to reset here.
  }

  return (
    <Screen>
      <Card>
        {/* The card's own gutters give the column its room back on a narrow card at the largest text
            size (Studio F3): `main` in `Screen` is the container these measure. */}
        <CardHeader className="items-center text-center compact:@max-[15rem]:px-2">
          <div className="mb-2 flex size-12 items-center justify-center rounded-full bg-primary">
            <ShieldCheck className="size-6 text-primary-foreground" aria-hidden />
          </div>
          <h1 className="text-xl font-semibold tracking-tight">
            Create your vault
          </h1>
          <CardDescription>
            Set a master password to encrypt your vault.
          </CardDescription>
        </CardHeader>
        <CardContent className="compact:@max-[15rem]:px-2">
          <form onSubmit={onSubmit} className="@container flex flex-col gap-4" aria-busy={submitting}>
            <div className="flex flex-col gap-1.5">
              <Label htmlFor="password">Master password</Label>
              <Input
                id="password"
                type="password"
                autoComplete="new-password"
                className="h-auto min-h-10"
                value={password}
                onChange={(event) => setPassword(event.target.value)}
                aria-invalid={tooShort}
              />
              {tooShort && (
                <p className="text-xs text-muted-foreground">
                  Use at least {MIN_LENGTH} characters.
                </p>
              )}
              <div className="mt-1">
                <PasswordStrengthMeter password={password} />
              </div>
            </div>

            <div className="flex flex-col gap-1.5">
              <Label htmlFor="confirm">Confirm password</Label>
              <Input
                id="confirm"
                type="password"
                autoComplete="new-password"
                className="h-auto min-h-10"
                value={confirm}
                onChange={(event) => setConfirm(event.target.value)}
                aria-invalid={mismatch}
              />
              {mismatch && (
                <p className="text-xs text-loss">Passwords do not match.</p>
              )}
            </div>

            <div className="flex flex-col gap-1.5">
              <Label htmlFor="base-currency">Base currency</Label>
              <select
                id="base-currency"
                className="flex min-h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background"
                value={baseCurrency}
                onChange={(event) => setBaseCurrency(event.target.value)}
              >
                {BASE_CURRENCIES.map((currency) => (
                  <option key={currency.value} value={currency.value}>
                    {currency.label}
                  </option>
                ))}
              </select>
              {/* A native select cannot wrap, so at the largest text size its closed value is cut off
                  sideways. On a narrow card the full label is also shown as text. The select already
                  announces its own value, so this copy is for the eyes only. */}
              <p
                aria-hidden="true"
                data-testid="base-currency-value"
                className="hidden text-sm font-medium [overflow-wrap:anywhere] compact:@max-[15rem]:block"
              >
                {BASE_CURRENCIES.find((currency) => currency.value === baseCurrency)?.label}
              </p>
              <p className="text-xs text-muted-foreground">
                New accounts default to this. You can change it later in Settings.
              </p>
            </div>

            <NoResetWarning
              acknowledged={acknowledged}
              onAcknowledgedChange={setAcknowledged}
            />

            {error && (
              <p role="alert" className="text-sm text-loss">
                {error}
              </p>
            )}

            <Button
              type="submit"
              disabled={!canSubmit}
              className="h-auto min-h-10 whitespace-normal py-2 [overflow-wrap:anywhere] compact:@max-[15rem]:px-1"
            >
              {submitting ? "Creating…" : "Create vault"}
            </Button>
          </form>

          <p className="mt-4 flex items-center justify-center gap-1.5 text-xs text-muted-foreground">
            <Lock className="size-3.5" aria-hidden />
            {systemBackupDevice
              ? "Encrypted on this device. DohFlow never uploads it."
              : "Encrypted on this device. Never uploaded."}
          </p>
          {systemBackupDevice && (
            <p
              role="note"
              data-testid="system-backup-disclosure"
              className="mt-1 text-center text-xs text-muted-foreground"
            >
              {systemBackupDisclosure(systemBackupDevice)}
            </p>
          )}

          <div className="mt-4">
            <RestoreFromBackup />
          </div>
        </CardContent>
      </Card>
    </Screen>
  );
}
