import { type UpdateInfo, openInBrowser } from "../bridge";
import { type AppUpdateControls, useDownloadPercent } from "../hooks/useAppUpdate";
import { useT } from "../i18n";

/**
 * 顶部的新版本横条。
 *
 * 宿主支持应用内安装时是两步：「下载更新」→（进度）→「重启并安装」；
 * 不支持、或者那条路失败了，就是原来的「去下载」（开浏览器）。该给哪个
 * 由 lib/appUpdate 的 updateAction 定，这里只管画。
 *
 * 单拎成组件是为了进度：百分比订的是 useDownloadPercent，变的时候只重渲染
 * 这一条，不牵动 App。
 */
export function UpdateBanner({
  info,
  controls,
  onDismiss,
}: {
  info: UpdateInfo;
  controls: AppUpdateControls;
  onDismiss: () => void;
}) {
  const { t } = useT();
  const { install, action, download, restart } = controls;
  const percent = useDownloadPercent();
  // 下好之后以宿主回的版本为准：横条是按「检查」那一刻的结果挂上来的，
  // 下载时清单里可能已经是更新的一版了。
  const version =
    install.phase === "ready" || install.phase === "installing"
      ? install.version
      : (info.latest ?? "");

  let text: string;
  let button: { label: string; onClick: () => void } | null = null;
  switch (action) {
    case "download":
      text = t("app.update.released", { version });
      button = { label: t("app.update.install"), onClick: () => void download() };
      break;
    case "downloading":
      text =
        percent === null
          ? t("app.update.downloading", { version })
          : t("app.update.downloadingPercent", { version, percent: String(percent) });
      break;
    case "restart":
      text = t("app.update.ready", { version });
      button = { label: t("app.update.restart"), onClick: () => void restart() };
      break;
    case "installing":
      text = t("app.update.installing", { version });
      break;
    case "external":
    case "none":
      text =
        install.phase === "failed"
          ? t("app.update.failed")
          : t("app.update.released", { version });
      button = { label: t("app.update.download"), onClick: () => void openInBrowser(info.url) };
      break;
  }

  return (
    <div className="update-banner" role="status">
      {/* 失败的技术细节（网络错误、权限）放在悬停提示里，横条上只留一句人话。 */}
      <span title={install.phase === "failed" ? install.error : undefined}>{text}</span>
      {button ? (
        <button className="ghost" onClick={button.onClick}>
          {button.label}
        </button>
      ) : null}
      {/* 正在安装时不给关：马上就重启了，关掉横条只会让人以为没在装。 */}
      {action === "installing" ? null : (
        <button
          className="update-banner-dismiss"
          onClick={onDismiss}
          title={t("common.close")}
          aria-label={t("common.close")}
        >
          ×
        </button>
      )}
    </div>
  );
}
