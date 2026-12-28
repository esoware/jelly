import { useQuery } from "@tanstack/react-query"
import { Navigate, useNavigate, useSearch } from "@tanstack/react-router"
import { useState } from "react"

import type { WalletRecord } from "@/ipc/bindings.gen.ts"
import { hasCode, hasLostVault, ipc } from "@/ipc/client.ts"
import type { IpcError } from "@/ipc/client.ts"
import { describeFailure } from "@/lib/failure.ts"
import { appQueries } from "@/query/app.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { settingQueries } from "@/query/setting.ts"
import { walletKeys, walletQueries } from "@/query/wallet.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import { useDialogPayload } from "@/ui/dialog.tsx"
import { Field } from "@/ui/field.tsx"
import { Icon } from "@/ui/icon.tsx"
import { PasswordInput } from "@/ui/password-input.tsx"
import { Select, SelectItem, SelectPopup, SelectTrigger } from "@/ui/select.tsx"
import { ConnectionDialog } from "@/widgets/connection.tsx"
import { MonoWithCopy } from "@/widgets/copyable.tsx"
import { DeleteWalletDialog, ForgetWalletDialog } from "@/widgets/dialogs.tsx"
import { WalletAvatar, walletBadges } from "@/widgets/logos.tsx"
import { Splash } from "@/widgets/splash.tsx"

const UNLOCK_FAILURE_TITLE = "Could not unlock the wallet"

const FORGOTTEN_PASSWORD_HINT =
    "Forgot it? Choose Add wallet and restore from your seed phrase. Delete this one once the new one shows your funds."

const RECOVERED_NAME = /^Recovered wallet \d+$/u

interface VaultTrouble {
    heading: string
    message: string
}

const RESTORE_ADVICE =
    "If not, choose Add wallet and restore from your seed phrase. Standalone keys come back only from an export you made earlier."

const VAULT_TROUBLES = new Map<IpcError["code"], VaultTrouble>([
    [
        "vault_missing",
        {
            heading: "Key file missing",
            message: `The file with this wallet's keys is not in Jelly's folder, so no password opens the wallet. If you have a copy of the file, put it back and try again. ${RESTORE_ADVICE}`,
        },
    ],
    [
        "vault_unreadable",
        {
            heading: "Key file damaged",
            message: `Jelly cannot read the file with this wallet's keys, so no password opens the wallet. Do not delete the file. If you have an older copy of it, keep the damaged one elsewhere, put the copy in its place, and try again. ${RESTORE_ADVICE}`,
        },
    ],
    [
        "vault_too_new",
        {
            heading: "Saved by a newer Jelly",
            message:
                "A newer version of Jelly saved this wallet, and this version cannot read it. Its keys are unchanged. Update Jelly to open it.",
        },
    ],
    [
        "master_key_missing",
        {
            heading: "Keychain entry missing",
            message: `Opening this wallet takes an entry in this computer's keychain, and it is not there. No password can replace it. The wallet's own file is unchanged. If it comes from another computer or user account, open it there. ${RESTORE_ADVICE} Delete this one only once the new one shows your funds.`,
        },
    ],
])

interface ForgetTarget {
    wallet: WalletRecord
    isFileDamaged: boolean
}

interface UnlockWallet {
    walletId: number
    password: string
    passphrase: string | null
}

export function UnlockView() {
    const preselectedId = useSearch({
        from: "/unlock",
        select: (search) => search.walletId ?? null,
    })
    const navigate = useNavigate()
    const wallets = useQuery(walletQueries.all())
    const settings = useQuery(settingQueries.all())

    const [chosenId, setChosenId] = useState(preselectedId)
    const [password, setPassword] = useState("")
    const [passphrase, setPassphrase] = useState("")
    const dataDir = useQuery(appQueries.dataDir())
    const deleteDialog = useDialogPayload<WalletRecord>()
    const forgetDialog = useDialogPayload<ForgetTarget>()
    const [isConnectionOpen, setIsConnectionOpen] = useState(false)

    const unlock = useIpcMutation<null, UnlockWallet>({
        mutationFn: (variables) =>
            ipc.unlockWallet(variables.walletId, variables.password, variables.passphrase),
        errorTitle: null,
        invalidates: [walletKeys.root],
        shouldRefreshOnError: true,
    })

    if (wallets.isPending || settings.isPending) {
        return <Splash />
    }

    if (wallets.isError) {
        return (
            <div className="flex h-full scroll-y-4 items-center justify-center">
                <div className="w-72 space-y-3">
                    <Callout tone="danger" heading="Could not list your wallets">
                        {describeFailure(wallets.error)}
                    </Callout>
                    <Button
                        variant="secondary"
                        className="w-full"
                        onClick={() => {
                            void wallets.refetch()
                        }}
                    >
                        Try again
                    </Button>
                </div>
            </div>
        )
    }

    const rows = wallets.data
    const lastId = settings.data?.lastWalletId ?? null
    const selected =
        rows.find((row) => row.id === chosenId) ??
        rows.find((row) => row.id === lastId) ??
        rows.at(0)
    if (selected === undefined) {
        return <Navigate to="/setup" replace />
    }

    const isPassphraseRequired = selected.passphrasePolicy === "prompt"
    const isWrongPassword = hasCode(unlock.error, "wrong_password")
    const passwordError = isWrongPassword ? describeFailure(unlock.error) : null
    const vaultTrouble = unlock.error === null ? undefined : VAULT_TROUBLES.get(unlock.error.code)
    const formError =
        unlock.error === null || isWrongPassword || vaultTrouble !== undefined
            ? null
            : describeFailure(unlock.error)
    const isBlocked = unlock.isPending || password.length === 0

    function clearFailure(): void {
        if (unlock.isError) {
            unlock.reset()
        }
    }

    function startOver(): void {
        setChosenId(null)
        setPassword("")
        setPassphrase("")
        unlock.reset()
    }

    return (
        <div className="flex h-full scroll-y-4 items-center justify-center">
            <form
                className="w-72 space-y-3 py-4"
                onSubmit={(e) => {
                    e.preventDefault()
                    if (isBlocked) {
                        return
                    }
                    unlock.mutate({
                        walletId: selected.id,
                        password,
                        passphrase: isPassphraseRequired ? passphrase : null,
                    })
                }}
            >
                {rows.length > 1 ? (
                    <Field label="Wallet">
                        <Select
                            value={String(selected.id)}
                            onValueChange={(value) => {
                                setChosenId(Number(value))
                                setPassphrase("")
                                clearFailure()
                            }}
                        >
                            <SelectTrigger className="w-full">
                                <WalletAvatar color={selected.color} />
                                {selected.name}
                            </SelectTrigger>
                            <SelectPopup>
                                {rows.map((row) => (
                                    <SelectItem
                                        key={row.id}
                                        value={String(row.id)}
                                        badges={walletBadges(row)}
                                    >
                                        <WalletAvatar color={row.color} />
                                        {row.name}
                                    </SelectItem>
                                ))}
                            </SelectPopup>
                        </Select>
                    </Field>
                ) : null}

                {RECOVERED_NAME.test(selected.name) ? (
                    <Callout heading="Recovered wallet">
                        Jelly found the file with this wallet&apos;s keys, but not the rest of its
                        entry. It opens with the password it always had. After you unlock it, add
                        its addresses again on each chain you use, and rename it in Settings.
                    </Callout>
                ) : null}

                <Field
                    label="Password"
                    error={passwordError}
                    hint={isWrongPassword ? FORGOTTEN_PASSWORD_HINT : undefined}
                >
                    <PasswordInput
                        autoFocus
                        autoComplete="current-password"
                        value={password}
                        onChange={(e) => {
                            setPassword(e.target.value)
                            clearFailure()
                        }}
                    />
                </Field>

                {isPassphraseRequired ? (
                    <Field
                        label="Passphrase"
                        hint="Enter the passphrase you used to create this wallet. Leave blank if there is none."
                    >
                        <PasswordInput
                            autoComplete="off"
                            value={passphrase}
                            onChange={(e) => {
                                setPassphrase(e.target.value)
                                clearFailure()
                            }}
                        />
                    </Field>
                ) : null}

                {formError === null ? null : (
                    <Callout tone="danger" heading={UNLOCK_FAILURE_TITLE}>
                        {formError}
                    </Callout>
                )}

                {vaultTrouble === undefined ? null : (
                    <Callout tone="danger" heading={vaultTrouble.heading}>
                        {vaultTrouble.message}
                    </Callout>
                )}

                {hasLostVault(unlock.error) ? (
                    <>
                        {dataDir.data === undefined ? null : (
                            <div className="space-y-1">
                                <p className="text-caption text-fg-muted">
                                    {`Jelly's folder, with the key files in "vaults"`}
                                </p>
                                <MonoWithCopy
                                    value={dataDir.data}
                                    className="text-caption text-fg-faint"
                                />
                            </div>
                        )}
                        <Button
                            variant="secondary"
                            size="sm"
                            className="w-full"
                            onClick={() => {
                                forgetDialog.show({
                                    wallet: selected,
                                    isFileDamaged: hasCode(unlock.error, "vault_unreadable"),
                                })
                            }}
                        >
                            Remove from the list...
                        </Button>
                    </>
                ) : null}

                <Button
                    type="submit"
                    className="w-full"
                    isLoading={unlock.isPending}
                    disabled={isBlocked}
                >
                    Unlock
                </Button>

                <div className="flex justify-center">
                    <Button
                        variant="ghost-danger"
                        size="sm"
                        disabled={unlock.isPending}
                        onClick={() => {
                            deleteDialog.show(selected)
                        }}
                    >
                        <Icon name="remove" />
                        Delete wallet
                    </Button>
                    <Button
                        variant="ghost"
                        size="sm"
                        onClick={() => {
                            void navigate({ to: "/setup" })
                        }}
                    >
                        <Icon name="add" />
                        Add wallet
                    </Button>
                </div>

                <div className="flex justify-center">
                    <Button
                        variant="ghost"
                        size="sm"
                        onClick={() => {
                            setIsConnectionOpen(true)
                        }}
                    >
                        <Icon name="settings" />
                        Network settings
                    </Button>
                </div>
            </form>
            <ConnectionDialog open={isConnectionOpen} onOpenChange={setIsConnectionOpen} />
            {deleteDialog.payload === null ? null : (
                <DeleteWalletDialog
                    key={deleteDialog.key}
                    {...deleteDialog.props}
                    wallet={deleteDialog.payload}
                    onDeleted={startOver}
                />
            )}
            {forgetDialog.payload === null ? null : (
                <ForgetWalletDialog
                    key={forgetDialog.key}
                    {...forgetDialog.props}
                    {...forgetDialog.payload}
                    onForgotten={startOver}
                />
            )}
        </div>
    )
}
