import { createSignal, onSettled } from "solid-js";

export interface CopyButtonProps {
  readonly value: string;
  readonly label?: string;
}

type CopyStatus = "idle" | "copied" | "failed";

export function CopyButton(props: CopyButtonProps) {
  const [status, setStatus] = createSignal<CopyStatus>("idle");
  let timer: ReturnType<typeof setTimeout> | null = null;

  onSettled(() => {
    return () => {
      if (timer !== null) {
        clearTimeout(timer);
        timer = null;
      }
    };
  });

  const handleCopy = async (): Promise<void> => {
    if (timer !== null) {
      clearTimeout(timer);
      timer = null;
    }
    try {
      if (typeof navigator === "undefined" || navigator.clipboard === undefined) {
        throw new Error("Clipboard API unavailable");
      }
      await navigator.clipboard.writeText(props.value);
      setStatus("copied");
      timer = setTimeout(() => setStatus("idle"), 2500);
    } catch {
      setStatus("failed");
      timer = setTimeout(() => setStatus("idle"), 4000);
    }
  };

  return (
    <button
      type="button"
      class={[
        "btn",
        "btn-xs",
        { "btn-copy-ok": status() === "copied", "btn-copy-fail": status() === "failed" },
      ]}
      aria-label={props.label ?? "Copy to clipboard"}
      onClick={() => void handleCopy()}
    >
      {status() === "copied" ? "Copied" : status() === "failed" ? "Copy failed" : "Copy"}
    </button>
  );
}
