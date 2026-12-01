import { t } from "./i18n";
import { bytes, type LibraryGame } from "./types";

export function LibraryStorageFacts({ game, measuring }: {
  game: LibraryGame;
  measuring?: boolean;
}) {
  const { path, runtimePath, sizeBytes, sizeStatus, installedSizeBytes } = game;
  const sourceSize = sizeBytes !== null
    ? bytes(sizeBytes)
    : sizeStatus === "unavailable"
      ? t("Unavailable")
      : measuring ? t("Measuring…") : t("Not measured");

  return (
    <>
      <div>
        <dt>{t("Source path")}</dt>
        <dd className="library-path">{path || t("Not reported")}</dd>
      </div>
      {runtimePath && runtimePath !== path && (
        <div>
          <dt>{t("Game path")}</dt>
          <dd className="library-path">{runtimePath}</dd>
        </div>
      )}
      <div>
        <dt>{t("Source size")}</dt>
        <dd>{sourceSize}</dd>
      </div>
      <div>
        <dt>{t("Size reported by console")}</dt>
        <dd>{installedSizeBytes === null ? t("Not reported") : bytes(installedSizeBytes)}</dd>
      </div>
    </>
  );
}
