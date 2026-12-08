// The file-change glyph for a jj working-copy file: the shared added/deleted/modified squares, and
// a danger-tinted square for a conflicted file. Renames and copies read as modified.

import SquareX from "lucide-react-native/icons/square-x";
import type { ReactElement } from "react";
import { useTranslation } from "react-i18next";
import { withUnistyles } from "react-native-unistyles";
import { FileChangeIcon } from "@/components/file-change-icon";
import type { Theme } from "@/styles/theme";
import type { JjFile } from "../wire";

const ThemedSquareX = withUnistyles(SquareX);
const dangerMapping = (theme: Theme) => ({ color: theme.colors.statusDanger });

export function FileStatusIcon({
  file,
}: {
  file: Pick<JjFile, "status" | "conflict">;
}): ReactElement {
  const { t } = useTranslation();
  if (file.conflict) {
    return (
      <ThemedSquareX
        size={14}
        uniProps={dangerMapping}
        accessibilityLabel={t("rustV2.jj.file.conflict")}
      />
    );
  }
  if (file.status === "added" || file.status === "deleted") {
    return <FileChangeIcon change={file.status} />;
  }
  return <FileChangeIcon change="modified" />;
}
