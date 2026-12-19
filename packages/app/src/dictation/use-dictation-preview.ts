import { useLayoutEffect, useRef, type RefObject } from "react";
import type { EditingTextInputHandle } from "@/components/ui/text-input";
import { awaitsDictationDecision, type DictationStatus } from "@/hooks/use-dictation";
import { appendDictationTranscript } from "./draft";

/** Display provisional text without publishing it to the draft owner. */
export function useDictationPreview(
  inputRef: RefObject<Pick<EditingTextInputHandle, "replaceText"> | null>,
  draftRef: RefObject<string>,
  active: boolean,
  status: DictationStatus,
  transcript: string,
) {
  // A failed or empty result waits for the user's decision with the draft alone in the editor.
  const preview = active && !awaitsDictationDecision(status) ? transcript : "";
  const showingPreview = useRef(false);
  useLayoutEffect(() => {
    if (!preview && !showingPreview.current) return;
    showingPreview.current = Boolean(preview);
    const text = appendDictationTranscript(draftRef.current, preview);
    inputRef.current?.replaceText(
      text,
      preview ? { start: text.length, end: text.length } : undefined,
    );
  }, [draftRef, inputRef, preview]);
}
