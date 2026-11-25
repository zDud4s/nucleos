import { useQueries, useQueryClient } from "@tanstack/react-query";
import { useEffect, useMemo, useRef, useState } from "react";
import {
  abortChatTransfer,
  beginChatTransfer,
  finishChatTransfer,
  importChatTransfer,
  packageChatTransfer,
  previewChatTransfer,
  useChatProject,
  type ChatTransferPreview,
} from "../data/chats";
import { apiFetch, isApiRefusal } from "../data/client";
import { chatMachineOf, machinesForProject, rememberChatMachine } from "../data/chatMachines";
import { refusalLabel, useTakeProject } from "../data/holder";
import { keys } from "../data/keys";
import { pairedMachine, type MachineId } from "../data/machineStore";
import { useMachines, withMachine } from "../data/machines";
import { requestNativeStepUp } from "../remote/nativeTransport";
import { isRemote } from "../remote/host";
import { Button, ErrorNote, Modal, Select, Tip, Radio, StateView } from "../ui";

type Project = { project_root: string | null; remote?: string | null };
type When = "after_turn" | "now";

export function unreachableOriginNotice(source: MachineId, reachable: boolean): string | null {
  return source === "here" || reachable ? null : "This chat's machine is unreachable, so it cannot be moved.";
}

function message(error: unknown): string {
  if (isApiRefusal(error)) return error.detail;
  return error instanceof Error && error.message !== "" ? error.message : "The move could not be completed.";
}

export async function stepUpForMove(machine: MachineId): Promise<void> {
  if (machine === "here") return;
  const paired = pairedMachine(machine);
  if (paired === undefined) throw new Error("The destination machine is no longer paired.");
  const outcome = await requestNativeStepUp(paired, "move_chat");
  if (outcome.kind === "failed") throw new Error(outcome.detail);
}

export async function finishWithRetry(finish: () => Promise<void>, attempts = 3): Promise<void> {
  let failure: unknown;
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    try {
      await finish();
      return;
    } catch (error) {
      failure = error;
      if (isOriginChangedAfterExpiry(error)) throw error;
      if (attempt + 1 < attempts) await new Promise((resolve) => window.setTimeout(resolve, 250 * (attempt + 1)));
    }
  }
  throw failure;
}

class ImportResponseUnknownError extends Error {
  constructor(readonly responseError: unknown) {
    super(message(responseError));
    this.name = "ImportResponseUnknownError";
  }
}

function isDefiniteImportRefusal(error: unknown): boolean {
  return isApiRefusal(error) && error.status >= 400 && error.status < 500;
}

function isOriginChangedAfterExpiry(error: unknown): boolean {
  return isApiRefusal(error) && error.code === "origin_changed_after_expiry";
}

async function importWithRetry<T>(
  importChat: () => Promise<T>,
  attempts = 3,
  outcomeAlreadyUnknown = false,
): Promise<T> {
  let failure: unknown;
  let outcomeUnknown = outcomeAlreadyUnknown;
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    try {
      return await importChat();
    } catch (error) {
      failure = error;
      if (isDefiniteImportRefusal(error) && !outcomeUnknown) throw error;
      outcomeUnknown ||= !isDefiniteImportRefusal(error);
      if (attempt + 1 < attempts) await new Promise((resolve) => window.setTimeout(resolve, 250 * (attempt + 1)));
    }
  }
  throw new ImportResponseUnknownError(failure);
}

export async function abortStartedMove(
  active: { transferId: string } | null,
  abort: (transferId: string) => Promise<void>,
): Promise<boolean> {
  if (active === null) return false;
  await abort(active.transferId);
  return true;
}

/** Runs the frozen half of a move, restoring the origin whenever it cannot finish. */
export async function finalizeChatMove<T>({
  begin,
  packageChat,
  importChat,
  finish,
  abort,
}: {
  begin: () => Promise<void>;
  packageChat: () => Promise<unknown>;
  importChat: (packageBody: unknown) => Promise<T>;
  finish: () => Promise<void>;
  abort: () => Promise<void>;
}): Promise<T> {
  let began = false;
  let imported = false;
  try {
    began = true;
    await begin();
    const packageBody = await packageChat();
    const result = await importWithRetry(() => importChat(packageBody)).catch((error: unknown) => {
      if (error instanceof ImportResponseUnknownError) imported = true;
      throw error;
    });
    imported = true;
    await finishWithRetry(finish);
    return result;
  } catch (error) {
    if (began && !imported) {
      try {
        await abort();
      } catch (abortError) {
        const original = message(error);
        throw new Error(`${original} The original machine could not confirm that the chat was restored: ${message(abortError)}`);
      }
    }
    throw error;
  }
}

/** Unsaved work: a turn in flight or something a move now would end. */
export function hasUnsavedChanges(preview: ChatTransferPreview): boolean {
  return preview.running || preview.will_stop.length > 0;
}

/** The confirmation dialog and transaction for moving one chat to another machine. */
export function MoveChatDialog({
  chatId,
  open,
  onOpenChange,
}: {
  chatId: string;
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const source = chatMachineOf(chatId);
  const project = useChatProject(chatId);
  const machines = useMachines();
  const queryClient = useQueryClient();
  const take = useTakeProject();
  const cwd = project.data?.cwd ?? null;
  const projectLists = useQueries({
    queries: machines.map((machine) => ({
      queryKey: withMachine(keys.projects.all, machine.id),
      queryFn: () => apiFetch<Project[]>("/projects", undefined, machine.id),
      enabled: cwd !== null && machine.reachable,
      staleTime: 60_000,
    })),
  });
  const sourceIndex = machines.findIndex((machine) => machine.id === source);
  const sourceProject = useMemo(() => {
    if (cwd === null) return null;
    const found = sourceIndex < 0 ? undefined : projectLists[sourceIndex].data?.find((item) => item.project_root === cwd);
    return found === undefined ? undefined : { machine: source, remote: found.remote ?? null };
  }, [cwd, projectLists, source, sourceIndex]);
  const offered =
    cwd !== null && sourceProject === undefined
      ? [source]
      : machinesForProject(
          sourceProject,
          machines.map((machine) => machine.id),
          machines.map((machine, index) => ({ machine: machine.id, projects: projectLists[index].data })),
        );
  const destinations = isRemote() ? [] : machines.filter((machine) => machine.id !== source && offered.includes(machine.id));
  const sourceView = machines.find((machine) => machine.id === source);
  const originProblem = unreachableOriginNotice(source, sourceView?.reachable === true);
  const originReachable = originProblem === null;
  const [destination, setDestination] = useState<MachineId | null>(null);
  const [when, setWhen] = useState<When>("after_turn");
  const [preview, setPreview] = useState<ChatTransferPreview | null>(null);
  const [progress, setProgress] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const begun = useRef<{ transferId: string; done: boolean; phase: "begin" | "transferring" | "imported" } | null>(null);
  const pendingImport = useRef<(() => Promise<unknown>) | null>(null);
  const pendingFinish = useRef<(() => Promise<void>) | null>(null);
  const pendingDestination = useRef<MachineId | null>(null);
  const pendingDestinationName = useRef<string | null>(null);
  const pendingMachineId = useRef<string | null>(null);
  const [retry, setRetry] = useState<"import" | "finish" | null>(null);
  /** Set once the transfer finished and the project take is still owed: only the take may run again. */
  const [moved, setMoved] = useState<{ to: MachineId; uid: string } | null>(null);
  const [takeRefusal, setTakeRefusal] = useState<{ label: string; detail: string } | null>(null);

  useEffect(() => {
    if (destination === null || !destinations.some((machine) => machine.id === destination)) {
      setDestination(destinations[0]?.id ?? null);
    }
  }, [destination, destinations]);

  const cancel = async () => {
    const active = begun.current;
    if (active !== null && !active.done && active.phase === "transferring") {
      setError("The chat is still being transferred. Keep this dialog open until the destination replies.");
      return;
    }
    if (active !== null && !active.done && active.phase === "imported") {
      setError("The chat has arrived on the destination. Retry completing the origin close-out instead.");
      return;
    }
    if (active !== null && !active.done) {
      setProgress("Restoring the chat on its original machine…");
      try {
        await abortStartedMove(active, async (transferId) => await abortChatTransfer(chatId, transferId, source));
      } catch {
        setError("The move was cancelled, but the original machine could not confirm that the chat was restored.");
        return;
      }
    }
    begun.current = null;
    pendingImport.current = null;
    pendingFinish.current = null;
    pendingDestination.current = null;
    pendingDestinationName.current = null;
    setRetry(null);
    onOpenChange(false);
  };

  const closeUnknownImport = () => {
    begun.current = null;
    pendingImport.current = null;
    pendingFinish.current = null;
    pendingDestination.current = null;
    pendingDestinationName.current = null;
    setPreview(null);
    setRetry(null);
    void queryClient.invalidateQueries({ queryKey: keys.chats.all });
    onOpenChange(false);
  };

  /** The offered destination that is the project's holder, when one is. */
  const holderDestination = async (holderMachineId: string): Promise<MachineId | null> => {
    for (const machine of destinations) {
      if (!machine.reachable) continue;
      let id: string | undefined = machine.machine_id;
      if (id === undefined && machine.id === "here") {
        try {
          id = (await apiFetch<{ machine_id?: string }>("/machine")).machine_id;
        } catch {
          id = undefined;
        }
      }
      if (id === holderMachineId) return machine.id;
    }
    return null;
  };

  /** After a finished move the destination takes the project over, unless it already holds it. */
  const runTake = async (to: MachineId, uid: string): Promise<boolean> => {
    setMoved({ to, uid });
    setTakeRefusal(null);
    setProgress("Taking the project over…");
    try {
      await take.mutateAsync({ uid, machine: to });
      setMoved(null);
      return true;
    } catch (cause) {
      setTakeRefusal(refusalLabel(cause));
      return false;
    } finally {
      setProgress(null);
    }
  };

  const followProject = async (to: MachineId, arrivedMachineId: string | null): Promise<boolean> => {
    const holder = preview?.project_holder ?? null;
    if (holder === null || arrivedMachineId === holder.machine_id) return true;
    return await runTake(to, holder.project_uid);
  };

  const closeMoved = () => {
    setMoved(null);
    setTakeRefusal(null);
    onOpenChange(false);
  };

  const retryTake = async () => {
    if (moved === null) return;
    if (await runTake(moved.to, moved.uid)) onOpenChange(false);
  };

  const inspect = async () => {
    if (!originReachable) {
      setError(originProblem ?? "This chat's machine is unreachable, so it cannot be moved.");
      return;
    }
    if (destination === null) return;
    setError(null);
    setProgress("Checking what will move…");
    try {
      const next = await previewChatTransfer(chatId, source);
      setPreview(next);
      if (next.project_holder != null && hasUnsavedChanges(next)) {
        const followed = await holderDestination(next.project_holder.machine_id);
        if (followed !== null) setDestination(followed);
      }
      if (!next.target_ok) setError(next.target_problem ?? "This chat cannot be moved from its current project.");
    } catch (cause) {
      setError(message(cause));
    } finally {
      setProgress(null);
    }
  };

  const move = async () => {
    if (destination === null || preview === null || !preview.target_ok) return;
    const transferId = crypto.randomUUID();
    let destinationName: string | null = null;
    setError(null);
    try {
      setProgress("Waiting for passkey confirmation…");
      await stepUpForMove(source);
      await stepUpForMove(destination);
      const destinationMachine = await apiFetch<{ name: string; machine_id?: string }>("/machine", undefined, destination);
      const namedDestination = destinationMachine.name;
      destinationName = namedDestination;
      const destinationId = destination === "here" ? `name:${namedDestination}` : destination;
      // The destination's own stable id is what the move history records; the alias in `to` is
      // only the fallback for a machine that predates the id.
      const closeOut = async () =>
        await finishChatTransfer(
          chatId,
          { transfer_id: transferId, to: destinationId, to_name: namedDestination, ...(destinationMachine.machine_id ? { to_machine_id: destinationMachine.machine_id } : {}) },
          source,
        );
      pendingFinish.current = closeOut;
      pendingMachineId.current = destinationMachine.machine_id ?? null;
      await finalizeChatMove({
        begin: async () => {
          setProgress(when === "after_turn" ? "Waiting for the current turn to finish…" : "Freezing the chat…");
          begun.current = { transferId, done: false, phase: "begin" };
          await beginChatTransfer(chatId, { when, transfer_id: transferId }, source);
          if (begun.current?.transferId !== transferId) throw new Error("The move was cancelled.");
          if (begun.current?.transferId === transferId) begun.current.phase = "transferring";
        },
        packageChat: async () => {
          setProgress("Packaging the chat…");
          return await packageChatTransfer(chatId, transferId, source);
        },
        importChat: async (packageBody) => {
          setProgress("Importing the chat on the destination…");
          const importAtDestination = async () => await importChatTransfer(transferId, packageBody as Parameters<typeof importChatTransfer>[1], destination);
          pendingImport.current = importAtDestination;
          pendingDestination.current = destination;
          pendingDestinationName.current = namedDestination;
          const imported = await importAtDestination();
          if (begun.current?.transferId === transferId) begun.current.phase = "imported";
          pendingImport.current = null;
          return imported;
        },
        finish: async () => {
          setProgress("Completing the move…");
          await closeOut();
        },
        abort: async () => await abortChatTransfer(chatId, transferId, source),
      });
      if (begun.current !== null) begun.current.done = true;
      begun.current = null;
      pendingImport.current = null;
      pendingFinish.current = null;
      pendingDestination.current = null;
      pendingDestinationName.current = null;
      setRetry(null);
      rememberChatMachine([chatId], destination);
      await queryClient.invalidateQueries({ queryKey: keys.chats.all });
      if (!(await followProject(destination, destinationMachine.machine_id ?? null))) return;
      onOpenChange(false);
    } catch (cause) {
      if (cause instanceof ImportResponseUnknownError) {
        setRetry("import");
        setError(`The move may have completed on ${pendingDestinationName.current ?? "the destination"}. Retry checks the same transfer before the origin is changed. ${message(cause.responseError)}`);
      } else if (isOriginChangedAfterExpiry(cause)) {
        begun.current = null;
        pendingImport.current = null;
        pendingFinish.current = null;
        pendingDestination.current = null;
        pendingDestinationName.current = null;
        setRetry(null);
        setError(`The chat now runs on ${destinationName ?? pendingDestinationName.current ?? "the destination"}; the origin took a new turn after the freeze expired, so both copies are live. Check the origin copy by hand.`);
      } else if (begun.current?.phase === "imported") {
        setRetry("finish");
        setError(`The move is complete on ${pendingDestinationName.current ?? "the destination"}; only close-out on ${sourceView?.name ?? source} is pending. Retry to finish it. ${message(cause)}`);
      } else {
        begun.current = null;
        pendingImport.current = null;
        pendingFinish.current = null;
        setError(message(cause));
      }
    } finally {
      setProgress(null);
    }
  };

  const retryCloseOut = async () => {
    const active = begun.current;
    if (active === null || active.phase !== "imported" || pendingFinish.current === null) return;
    setError(null);
    setProgress("Completing the move…");
    try {
      await finishWithRetry(pendingFinish.current);
      active.done = true;
      begun.current = null;
      pendingImport.current = null;
      pendingFinish.current = null;
      const arrivedAt = pendingDestination.current;
      if (arrivedAt !== null) rememberChatMachine([chatId], arrivedAt);
      pendingDestination.current = null;
      pendingDestinationName.current = null;
      setRetry(null);
      await queryClient.invalidateQueries({ queryKey: keys.chats.all });
      if (arrivedAt !== null && !(await followProject(arrivedAt, pendingMachineId.current))) return;
      onOpenChange(false);
    } catch (cause) {
      if (isOriginChangedAfterExpiry(cause)) {
        begun.current = null;
        pendingImport.current = null;
        pendingFinish.current = null;
        pendingDestination.current = null;
        pendingDestinationName.current = null;
        setRetry(null);
        setError(`The chat now runs at the destination; the origin took a new turn after the freeze expired, so both copies are live. Check the origin copy by hand.`);
      } else {
        setError(message(cause));
      }
    } finally {
      setProgress(null);
    }
  };

  const retryImport = async () => {
    const active = begun.current;
    const importAgain = pendingImport.current;
    const finish = pendingFinish.current;
    if (active === null || active.phase !== "transferring" || importAgain === null || finish === null) return;
    setError(null);
    setProgress("Checking whether the chat arrived on the destination…");
    try {
      await importWithRetry(importAgain, 3, true);
      active.phase = "imported";
      pendingImport.current = null;
      pendingDestination.current = destination;
      pendingDestinationName.current = pendingDestinationName.current ?? machines.find((machine) => machine.id === destination)?.name ?? null;
      setRetry("finish");
      await finishWithRetry(finish);
      active.done = true;
      begun.current = null;
      pendingFinish.current = null;
      const arrivedAt = pendingDestination.current;
      if (arrivedAt !== null) rememberChatMachine([chatId], arrivedAt);
      pendingDestination.current = null;
      pendingDestinationName.current = null;
      setRetry(null);
      await queryClient.invalidateQueries({ queryKey: keys.chats.all });
      if (arrivedAt !== null && !(await followProject(arrivedAt, pendingMachineId.current))) return;
      onOpenChange(false);
    } catch (cause) {
      if (cause instanceof ImportResponseUnknownError) {
        setRetry("import");
        setError(`The move may have completed on the destination. Retry checks the same transfer before the origin is changed. ${message(cause.responseError)}`);
      } else if (isOriginChangedAfterExpiry(cause)) {
        begun.current = null;
        pendingImport.current = null;
        pendingFinish.current = null;
        pendingDestination.current = null;
        pendingDestinationName.current = null;
        setRetry(null);
        setError("The chat now runs at the destination; the origin took a new turn after the freeze expired, so both copies are live. Check the origin copy by hand.");
      } else if (isDefiniteImportRefusal(cause)) {
        try {
          await abortChatTransfer(chatId, active.transferId, source);
          begun.current = null;
          pendingImport.current = null;
          pendingFinish.current = null;
          setRetry(null);
          setError(`The destination refused the import and the original chat was restored. ${message(cause)}`);
        } catch (abortError) {
          setError(`${message(cause)} The original machine could not confirm that the chat was restored: ${message(abortError)}`);
        }
      } else {
        setRetry("finish");
        setError(`The move is complete on the destination; only origin close-out is pending. Retry to finish it. ${message(cause)}`);
      }
    } finally {
      setProgress(null);
    }
  };

  const busy = progress !== null;
  const moving = begun.current !== null && !begun.current.done;
  return (
    <Modal
      open={open}
      onOpenChange={(next) => {
        if (next) onOpenChange(true);
        else if (moved !== null) closeMoved();
        else if (retry === "import") closeUnknownImport();
        else void cancel();
      }}
      title="Move chat"
      footer={
        <>
          {moved !== null ? (
            <Button variant="ghost" disabled={busy} onClick={closeMoved}>
              Close
            </Button>
          ) : retry === "import" ? (
            <Button variant="ghost" disabled={busy} onClick={closeUnknownImport}>
              Close
            </Button>
          ) : (
            <Button variant="ghost" disabled={(busy && begun.current?.phase !== "begin") || retry === "finish"} onClick={() => void cancel()}>
              Cancel
            </Button>
          )}
          {retry !== null && <Button variant="approve" disabled={busy} onClick={() => void (retry === "import" ? retryImport() : retryCloseOut())}>Retry</Button>}
          {moved !== null ? (
            <Button variant="approve" disabled={busy} onClick={() => void retryTake()}>
              Retry take
            </Button>
          ) : preview === null ? (
            <Button variant="approve" disabled={busy || moving || destination === null || !originReachable} onClick={() => void inspect()}>
              Review move
            </Button>
          ) : (
            <Button variant="approve" disabled={busy || moving || !preview.target_ok} onClick={() => void move()}>
              Move chat
            </Button>
          )}
        </>
      }
    >
      <div className="chats-helpers">
        <Tip name="About moving" tip="The current turn can finish; messages already queued move with this chat." />
        {originProblem !== null && <ErrorNote>{originProblem}</ErrorNote>}
        <label>
          Move to
          <Select aria-label="Move chat to" value={destination ?? ""} onChange={(event) => { setDestination(event.target.value); setPreview(null); setError(null); }} disabled={busy || moving}>
            {destinations.map((machine) => <option key={machine.id} value={machine.id} disabled={!machine.reachable}>{machine.name}</option>)}
          </Select>
        </label>
        {destinations.length === 0 && cwd !== null && (
          <StateView kind="empty" size="inline" title="No other machine can take this chat" detail="None reachable has its project" />
        )}
        {preview?.running === true && (
          <fieldset disabled={busy}>
            <legend>Running turn</legend>
            <label title="New messages wait and move in the queue"><Radio checked={when === "after_turn"} onChange={() => setWhen("after_turn")} /> Let it finish</label>
            <label title="Cuts the running turn"><Radio checked={when === "now"} onChange={() => setWhen("now")} /> Move now</label>
          </fieldset>
        )}
        {preview !== null && <TransferNotes preview={preview} />}
        {progress !== null && <p role="status">{progress}</p>}
        {retry === "import" && <p>The move may have completed at the destination. Close this dialog and check both machines before continuing.</p>}
        {error !== null && <ErrorNote>{error}</ErrorNote>}
        {takeRefusal !== null && <ErrorNote><span title={takeRefusal.detail}>{takeRefusal.label}</span></ErrorNote>}
      </div>
    </Modal>
  );
}

export function TransferNotes({ preview }: { preview: ChatTransferPreview }) {
  return <>
    <h2>
      Before you move
      <Tip name="About the freeze" tip="A running turn can finish first. While the move is frozen, new messages are refused until it arrives." />
    </h2>
    <h3>What stops</h3>
    {preview.will_stop.length === 0 ? <p>Nothing else will stop.</p> : <ul>{preview.will_stop.map((item) => <li key={item}>{item}</li>)}</ul>}
    <h3>What stays behind</h3>
    {preview.left_behind.length === 0 ? <p>No ignored files stay behind.</p> : <ul>{preview.left_behind.map((item) => <li key={item}>{item}</li>)}</ul>}
  </>;
}
