import { useQuery } from "@tanstack/react-query"
import { useState } from "react"
import type { ReactNode } from "react"

import type { DatabasePart, DatabaseRebuilt, ProxySetting } from "@/ipc/bindings.gen.ts"
import { closeWindow, errorFromPayload, ipc } from "@/ipc/client.ts"
import { describeFailure } from "@/lib/failure.ts"
import { appQueries } from "@/query/app.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { useStartupStatus } from "@/store.ts"
import { Button } from "@/ui/button.tsx"
import { Callout } from "@/ui/callout.tsx"
import {
    Dialog,
    DialogBody,
    DialogClose,
    DialogDescription,
    DialogFooter,
    DialogHeader,
    DialogPopup,
    DialogTitle,
} from "@/ui/dialog.tsx"
import { EmptyState } from "@/ui/empty-state.tsx"
import { MonoWithCopy } from "@/widgets/copyable.tsx"
import { ProxyEditor } from "@/widgets/proxy-editor.tsx"
import { Splash } from "@/widgets/splash.tsx"

interface FileLocationProps {
    label: string
    path: string
}

function FileLocation({ label, path }: FileLocationProps) {
    return (
        <div className="space-y-1">
            <p className="text-caption text-fg-muted">{label}</p>
            <MonoWithCopy value={path} className="text-caption text-fg-faint" />
        </div>
    )
}

interface StartupNoticeProps {
    title: string
    description: string
    isQuitDisabled?: boolean | undefined
    callout: ReactNode
    children: ReactNode
}

function StartupNotice({
    title,
    description,
    isQuitDisabled,
    callout,
    children,
}: StartupNoticeProps) {
    return (
        <div className="flex h-full items-center justify-center px-6">
            <div className="w-full max-w-md space-y-3">
                <EmptyState
                    title={title}
                    description={description}
                    action={
                        <Button
                            variant="secondary"
                            size="sm"
                            onClick={closeWindow}
                            disabled={isQuitDisabled}
                        >
                            Quit
                        </Button>
                    }
                />

                {callout}

                {children}
            </div>
        </div>
    )
}

const RESTART_ADVICE = "Check the log for details, then restart Jelly."

interface StartupFailedProps {
    message: string
    hasNewDatabase?: boolean | undefined
}

export function StartupFailed({ message, hasNewDatabase = false }: StartupFailedProps) {
    const dataDir = useQuery(appQueries.dataDir())

    return (
        <StartupNotice
            title="Jelly could not start"
            description={message}
            callout={
                <Callout tone="danger" heading="No wallet was opened">
                    {hasNewDatabase
                        ? RESTART_ADVICE
                        : `Your wallet files are unchanged. ${RESTART_ADVICE}`}
                </Callout>
            }
        >
            {dataDir.data === undefined ? null : (
                <FileLocation label="Wallet files and logs" path={dataDir.data} />
            )}
        </StartupNotice>
    )
}

const INITIAL_PROXY: ProxySetting = { kind: "socks5h", url: "" }

function ProxyRepair() {
    const save = useIpcMutation<null, ProxySetting | null>({
        mutationFn: ipc.repairProxy,
        errorTitle: "Could not save the proxy settings",
    })
    const isSaved = save.isSuccess

    return (
        <StartupNotice
            title={isSaved ? "Proxy settings saved" : "Fix your proxy settings"}
            description={
                isSaved
                    ? "Close and reopen Jelly to use the new connection settings."
                    : "Your saved proxy settings could not be used. Choose a connection to use when you reopen Jelly."
            }
            isQuitDisabled={save.isPending}
            callout={
                <Callout tone="warn" heading="Network access is blocked">
                    No wallet was opened. Saving these settings does not connect to the network.
                </Callout>
            }
        >
            {isSaved ? null : (
                <ProxyEditor
                    proxy={INITIAL_PROXY}
                    onSave={(proxy) => {
                        save.mutate(proxy)
                    }}
                    isPending={save.isPending}
                />
            )}
        </StartupNotice>
    )
}

const LOST_PARTS: Record<DatabasePart, string> = {
    wallets:
        "Entries or settings of wallets. With an entry, its addresses, labels, contacts, and tokens are gone too. If the wallet's key file is here, the wallet is listed as a recovered wallet and opens with its password.",
    addresses:
        "Addresses. Add them again on each chain you use. Standalone keys without an address are listed after you unlock.",
    contacts: "Contacts. Enter them again.",
    notes: "Notes you wrote on transactions.",
    tokens: "Tokens you added or hid. Add or hide them again.",
    endpoints: "Settings of endpoints. Check them under Network.",
    sends: "Records of payments on their way.",
}

interface DatabaseRebuiltDialogProps {
    rebuilt: DatabaseRebuilt
}

function DatabaseRebuiltDialog({ rebuilt }: DatabaseRebuiltDialogProps) {
    const [isOpen, setIsOpen] = useState(true)

    return (
        <Dialog open={isOpen} onOpenChange={setIsOpen} canCloseOnOutsideClick={false}>
            <DialogPopup>
                <DialogHeader>
                    <DialogTitle>Jelly replaced a damaged database</DialogTitle>
                    <DialogDescription>
                        {rebuilt.lost.length === 0
                            ? "Everything that does not load again by itself was copied to a new one."
                            : "What could still be read was copied to a new one. Some of it was lost."}
                    </DialogDescription>
                </DialogHeader>

                <DialogBody>
                    <Callout heading="Your keys are not in the database">
                        They are in the wallet files, which this did not touch. Do not delete those
                        files. Balances and activity load again after you unlock a wallet.
                    </Callout>

                    {rebuilt.lost.length === 0 ? null : (
                        <div className="space-y-1">
                            <p className="text-body font-semibold">What is missing or incomplete</p>
                            <ul className="list-disc space-y-1 pl-5 text-body text-fg-muted">
                                {rebuilt.lost.map((part) => (
                                    <li key={part}>{LOST_PARTS[part]}</li>
                                ))}
                            </ul>
                        </div>
                    )}

                    <Callout tone="warn" heading="Check before you send a payment again">
                        A payment you sent shortly before this can still go through, even while
                        Activity does not show it. Look up the recipient&apos;s address in an
                        explorer first.
                    </Callout>

                    <p className="text-caption text-fg-muted">
                        If a wallet file is lost too, the seed phrase restores its wallet, but a
                        standalone key comes back only from an export you made earlier.
                    </p>

                    <FileLocation label="Damaged database" path={rebuilt.movedTo} />
                </DialogBody>

                <DialogFooter>
                    <DialogClose render={<Button />}>Continue</DialogClose>
                </DialogFooter>
            </DialogPopup>
        </Dialog>
    )
}

interface StartupGateProps {
    children: ReactNode
}

export function StartupGate({ children }: StartupGateProps) {
    const status = useStartupStatus()

    if (status?.kind === "starting") {
        return <Splash />
    }

    const rebuilt = status?.rebuilt ?? null
    const rebuiltNotice =
        rebuilt === null ? null : <DatabaseRebuiltDialog key={rebuilt.movedTo} rebuilt={rebuilt} />

    if (status?.kind === "failed") {
        return (
            <>
                {status.canRepairProxy ? (
                    <ProxyRepair />
                ) : (
                    <StartupFailed
                        message={describeFailure(errorFromPayload(status.error))}
                        hasNewDatabase={rebuilt !== null}
                    />
                )}
                {rebuiltNotice}
            </>
        )
    }

    return (
        <>
            {children}
            {rebuiltNotice}
        </>
    )
}
