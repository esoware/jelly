import { useQueryClient, useSuspenseQuery } from "@tanstack/react-query"
import { useState } from "react"

import { hasCode, ipc } from "@/ipc/client.ts"
import { MONERO_SEED_NOTE } from "@/lib/chain.ts"
import { describeFailure } from "@/lib/failure.ts"
import { MAX_U32, parseWhole } from "@/lib/format.ts"
import { weakPasswordHint } from "@/lib/password.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { settingQueries, useSettingMutation } from "@/query/setting.ts"
import { useActiveWallet, useHasOwnMoneroSeed, walletKeys } from "@/query/wallet.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { useDialogPayload } from "@/ui/dialog.tsx"
import { Field } from "@/ui/field.tsx"
import { Icon } from "@/ui/icon.tsx"
import type { IconName } from "@/ui/icon.tsx"
import { Input } from "@/ui/input.tsx"
import { PasswordInput } from "@/ui/password-input.tsx"
import { SectionHeader } from "@/ui/section-header.tsx"
import { DetailList } from "@/widgets/copyable.tsx"
import { SecretRevealDialog } from "@/widgets/secret-reveal.tsx"

interface PasswordErrors {
    current: string | null
    next: string | null
    confirm: string | null
}

const NO_PASSWORD_ERRORS: PasswordErrors = { current: null, next: null, confirm: null }

interface PasswordChange {
    current: string
    next: string
}

function ChangePasswordForm() {
    const [current, setCurrent] = useState("")
    const [next, setNext] = useState("")
    const [confirm, setConfirm] = useState("")
    const [errors, setErrors] = useState<PasswordErrors>(NO_PASSWORD_ERRORS)

    const change = useIpcMutation<null, PasswordChange>({
        mutationFn: (variables) => ipc.changePassword(variables.current, variables.next),
        successToast: "Password changed",
        errorTitle: (error) =>
            hasCode(error, "wrong_password") ? null : "Could not change the password",
        onDone: () => {
            setCurrent("")
            setNext("")
            setConfirm("")
            setErrors(NO_PASSWORD_ERRORS)
        },
    })

    const passwordWarning = weakPasswordHint(next)
    const wrongPasswordError = hasCode(change.error, "wrong_password")
        ? describeFailure(change.error)
        : null

    return (
        <form
            className="space-y-3"
            onSubmit={(e) => {
                e.preventDefault()
                const found: PasswordErrors = {
                    current: current === "" ? "Enter your current password." : null,
                    next: next === "" ? "Enter a new password." : null,
                    confirm: next === confirm ? null : "The passwords do not match.",
                }
                setErrors(found)
                if (found.current !== null || found.next !== null || found.confirm !== null) {
                    return
                }
                change.mutate({ current, next })
            }}
        >
            <SectionHeader
                level="subsection"
                title="Change password"
                description="Enter your current password to set a new one."
            />

            <Field
                label="Current password"
                error={errors.current ?? wrongPasswordError}
                className="max-w-56"
            >
                <PasswordInput
                    size="sm"
                    autoComplete="current-password"
                    value={current}
                    onChange={(e) => {
                        setCurrent(e.target.value)
                        if (change.isError) {
                            change.reset()
                        }
                    }}
                />
            </Field>

            <Field
                label="New password"
                error={errors.next}
                hint={
                    passwordWarning === null ? undefined : (
                        <span className="text-warn">{passwordWarning}</span>
                    )
                }
                className="max-w-56"
            >
                <PasswordInput
                    size="sm"
                    autoComplete="new-password"
                    value={next}
                    onChange={(e) => {
                        setNext(e.target.value)
                    }}
                />
            </Field>
            <Field label="Confirm password" error={errors.confirm} className="max-w-56">
                <PasswordInput
                    size="sm"
                    autoComplete="new-password"
                    value={confirm}
                    onChange={(e) => {
                        setConfirm(e.target.value)
                    }}
                />
            </Field>

            <Button type="submit" variant="secondary" size="sm" isLoading={change.isPending}>
                Change password
            </Button>
        </form>
    )
}

interface SaveAutoLock {
    draft: string
    minutes: number
}

function AutoLockForm() {
    const settings = useSuspenseQuery(settingQueries.all())
    const [draft, setDraft] = useState<string | null>(null)
    const value = draft ?? String(settings.data.autoLockMinutes)
    const parsed = parseWhole(value, MAX_U32, "Enter whole minutes.")

    const save = useSettingMutation<SaveAutoLock>({
        mutationFn: (variables) => ipc.setAutoLockMinutes(variables.minutes),
        patch: (variables) => ({ autoLockMinutes: variables.minutes }),
        successToast: "Auto-lock saved",
        errorTitle: "Could not save the auto-lock timeout",
        onDone: (_data, variables) => {
            setDraft((current) => (current === variables.draft ? null : current))
        },
    })

    return (
        <form
            className="space-y-3 pt-3"
            onSubmit={(e) => {
                e.preventDefault()
                if (parsed.isOk && !save.isPending) {
                    save.mutate({ draft: value, minutes: parsed.value })
                }
            }}
        >
            <SectionHeader
                level="subsection"
                title="Auto-lock"
                description="Lock after this many idle minutes. Use 0 to stay unlocked."
            />

            <Field label="Idle minutes" error={parsed.isOk ? null : parsed.error}>
                <div className="flex items-center gap-2">
                    <Input
                        size="sm"
                        isMono
                        className="w-24"
                        inputMode="numeric"
                        value={value}
                        onChange={(e) => {
                            setDraft(e.target.value)
                        }}
                    />
                    <Button
                        type="submit"
                        variant="secondary"
                        size="sm"
                        isLoading={save.isPending}
                        disabled={!parsed.isOk}
                    >
                        Save
                    </Button>
                </div>
            </Field>
        </form>
    )
}

interface SecretExport {
    id: "phrase" | "passphrase" | "entropy" | "monero" | "monero-view-key"
    label: string
    icon: IconName
    title: string
    description?: string | undefined
    warning: string
    warningHeading?: string | undefined
    moneroNote?: string | undefined
    isWordGrid: boolean
    fetchSecret: (password: string) => Promise<string>
}

const EXPORTS: readonly SecretExport[] = [
    {
        id: "phrase",
        label: "Seed phrase...",
        icon: "phrase",
        title: "Export seed phrase",
        warning:
            "Keep these words private. They restore your wallet. If you use a passphrase, you also need it to recover your funds.",
        isWordGrid: true,
        fetchSecret: ipc.exportSeedPhrase,
    },
    {
        id: "passphrase",
        label: "View passphrase...",
        icon: "key",
        title: "View passphrase",
        warning:
            "Keep this passphrase private. You need it together with your seed phrase to recover your wallet.",
        isWordGrid: false,
        fetchSecret: ipc.exportSeedPassphrase,
    },
    {
        id: "entropy",
        label: "Seed entropy...",
        icon: "entropy",
        title: "Export seed entropy",
        warning:
            "This hex value restores the same keys as your seed phrase. Keep it private and back up your passphrase too, if you use one.",
        isWordGrid: false,
        fetchSecret: ipc.exportSeedEntropyHex,
    },
    {
        id: "monero",
        label: "Monero 25-word seed...",
        icon: "key",
        title: "Export Monero seed",
        warning:
            "These 25 words restore your Monero account and all its subaddresses in the official wallet or Feather. Anyone with them can spend your Monero.",
        moneroNote: "Enter this height with the words, or the other wallet scans the whole chain.",
        isWordGrid: true,
        fetchSecret: (password) => ipc.exportAccountSeed("monero", password),
    },
    {
        id: "monero-view-key",
        label: "Monero view key...",
        icon: "reveal",
        title: "Export Monero view key",
        description: "Give this only to someone who may see your whole Monero history.",
        warningHeading: "This shows all your Monero payments",
        warning:
            "Whoever has this key sees every past and future payment to your Monero account, on every subaddress. It cannot spend. A balance built from it ignores what you spend, so it reads too high after your first payment.",
        moneroNote:
            "A view-only wallet also needs your address at subaddress 0/0. Enter this height, or it scans the whole chain.",
        isWordGrid: false,
        fetchSecret: (password) => ipc.exportAccountViewKey("monero", password),
    },
]

const FIRST_MONERO_HEIGHT = 1_600_000

const FIRST_RINGCT_HEIGHT = 1_220_516

function restoresFromPhrase(secretExport: SecretExport): boolean {
    return secretExport.id === "phrase" || secretExport.id === "entropy"
}

interface MoneroRestoreHeightProps {
    height: number
    note: string
}

function MoneroRestoreHeight({ height, note }: MoneroRestoreHeightProps) {
    return (
        <>
            <DetailList items={[{ label: "Restore height", value: String(height) }]} />
            <p className="text-caption text-fg-muted">{note}</p>
        </>
    )
}

function ExportSecrets() {
    const client = useQueryClient()
    const { wallet } = useActiveWallet()
    const hasOwnMoneroSeed = useHasOwnMoneroSeed()
    const exportDialog = useDialogPayload<SecretExport>()
    const { payload } = exportDialog
    const canHaveStoredPassphrase = wallet === null || wallet.passphrasePolicy === "stored"
    const offeredExports = EXPORTS.filter(
        (secretExport) => secretExport.id !== "passphrase" || canHaveStoredPassphrase,
    )

    return (
        <div className="space-y-3 pt-3">
            <SectionHeader level="subsection" title="Export secrets" />

            <Callout tone="danger" heading="Keep your keys private">
                Anyone with an export can spend your funds. Only the Monero view key cannot spend,
                but it shows every payment to your Monero account.
            </Callout>

            <div className="flex flex-wrap gap-2">
                {offeredExports.map((secretExport) => (
                    <Button
                        key={secretExport.id}
                        variant="secondary"
                        size="sm"
                        onClick={() => {
                            exportDialog.show(secretExport)
                        }}
                    >
                        <Icon name={secretExport.icon} />
                        {secretExport.label}
                    </Button>
                ))}
            </div>

            {payload === null ? null : (
                <SecretRevealDialog
                    key={exportDialog.key}
                    {...exportDialog.props}
                    title={payload.title}
                    description={payload.description}
                    warning={
                        hasOwnMoneroSeed && restoresFromPhrase(payload)
                            ? `${payload.warning} ${MONERO_SEED_NOTE}`
                            : payload.warning
                    }
                    warningHeading={payload.warningHeading}
                    isWordGrid={payload.isWordGrid}
                    details={
                        payload.moneroNote === undefined ? null : (
                            <MoneroRestoreHeight
                                note={payload.moneroNote}
                                height={
                                    wallet?.restoreHeights.monero ??
                                    (hasOwnMoneroSeed ? FIRST_RINGCT_HEIGHT : FIRST_MONERO_HEIGHT)
                                }
                            />
                        )
                    }
                    fetchSecret={async (password) => {
                        const secret = await payload.fetchSecret(password)
                        void client.invalidateQueries({ queryKey: walletKeys.root })
                        return secret
                    }}
                />
            )}
        </div>
    )
}

interface SaveFileProps {
    title: string
    description: string
    icon: IconName
    save: () => Promise<string>
}

function SaveFile({ title, description, icon, save }: SaveFileProps) {
    const saveFile = useIpcMutation<string>({
        mutationFn: save,
        errorTitle: "Could not save the file",
        successToast: (name) => `Saved ${name}`,
    })

    return (
        <div className="space-y-3 pt-3">
            <SectionHeader level="subsection" title={title} description={description} />
            <Button
                variant="secondary"
                size="sm"
                isLoading={saveFile.isPending}
                onClick={() => {
                    saveFile.mutate()
                }}
            >
                <Icon name={icon} />
                Save to a file
            </Button>
        </div>
    )
}

export function SecurityView() {
    return (
        <>
            <SectionHeader
                level="page"
                title="Security"
                description="Opening this wallet requires your password and this device's system keychain."
            />

            <div className="space-y-3">
                <ChangePasswordForm />
                <AutoLockForm />
                <Callout heading="Copied files are not a backup">
                    A copy of Jelly&apos;s files does not open on another computer. Export the seed
                    phrase and each standalone key instead.
                </Callout>
                <ExportSecrets />
                <SaveFile
                    title="Contacts and labels"
                    description="Save this wallet's contacts and address labels to a file. It holds no keys, and Jelly cannot read it back in."
                    icon="contacts"
                    save={ipc.saveContactsFile}
                />
                <SaveFile
                    title="Transaction history"
                    description="Save every confirmed transaction of this wallet to a CSV file, with those on switched-off chains and of hidden tokens. Pending transactions and fiat values are left out."
                    icon="tokens"
                    save={ipc.saveHistoryFile}
                />
            </div>
        </>
    )
}
