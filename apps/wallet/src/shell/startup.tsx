import { useQuery } from "@tanstack/react-query"
import { useState } from "react"
import type { ReactNode } from "react"

import type { DatabaseRebuilt } from "@/ipc/bindings.gen.ts"
import { closeWindow, errorFromPayload } from "@/ipc/client.ts"
import { describeFailure } from "@/lib/failure.ts"
import { appQueries } from "@/query/app.ts"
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

interface StartupFailedProps {
    message: string
}

export function StartupFailed({ message }: StartupFailedProps) {
    const dataDir = useQuery(appQueries.dataDir())

    return (
        <div className="flex h-full items-center justify-center px-6">
            <div className="w-full max-w-md space-y-3">
                <EmptyState
                    title="Jelly could not start"
                    description={message}
                    action={
                        <Button variant="secondary" size="sm" onClick={closeWindow}>
                            Quit
                        </Button>
                    }
                />

                <Callout tone="danger" heading="No wallet was opened">
                    Your key files are unchanged. Check the log for details, then restart Jelly.
                </Callout>

                {dataDir.data === undefined ? null : (
                    <FileLocation label="Wallet files and logs" path={dataDir.data} />
                )}
            </div>
        </div>
    )
}

interface DatabaseRebuiltDialogProps {
    rebuilt: DatabaseRebuilt
}

function DatabaseRebuiltDialog({ rebuilt }: DatabaseRebuiltDialogProps) {
    const [isOpen, setIsOpen] = useState(true)

    return (
        <Dialog open={isOpen} onOpenChange={setIsOpen}>
            <DialogPopup>
                <DialogHeader>
                    <DialogTitle>Jelly reset the database</DialogTitle>
                    <DialogDescription>
                        Jelly could not read the database and replaced it with an empty one.
                    </DialogDescription>
                </DialogHeader>

                <DialogBody>
                    <Callout tone="warn" heading="Add your addresses again">
                        Your key files are still on this device. Unlock each wallet with its
                        password, add its addresses, and import the standalone keys you exported.
                        Jelly will then reload its balances and history. A key you never exported is
                        only in the file of its wallet, so do not delete the wallet or the file. A
                        payment you sent just before can still go through.
                    </Callout>

                    <FileLocation label="Old database" path={rebuilt.movedTo} />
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
                <StartupFailed message={describeFailure(errorFromPayload(status.error))} />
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
