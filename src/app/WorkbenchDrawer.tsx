import type { Dispatch, SetStateAction } from "react";

import {
  type AppInfo,
  encodeAppForComposer,
  type PanelState,
  type SessionInfo,
  type TabInfo,
} from "../bridge";
import { AppRunner } from "../components/AppsPage";
import { BrowserPanel } from "../components/BrowserPanel";
import { FilePreviewPanel } from "../components/FilePreview";
import type { TreeTarget } from "../components/FileTree";
import { GitChangesPanel } from "../components/GitChangesPanel";
import { PlanPanel } from "../components/PlanPanel";
import { ScopePanel } from "../components/ScopePanel";
import { SubagentPanel } from "../components/SubagentPanel";
import {
  tabId,
  WorkbenchEmpty,
  WorkbenchTabs,
  type WorkbenchState,
  type WorkbenchTab,
} from "../components/Workbench";
import { useT } from "../i18n";
import type { PlanState } from "../lib/plan";
import { emitWidgetPrompt } from "../lib/widgetPrompt";

/**
 * 右侧工作台抽屉的内容：标签栏，加上前台标签对应的那块面板（浏览器、Git
 * 改动、计划、应用、子 agent、文件预览）。抽屉的开合、宽度、标签组的状态
 * 都在 App 里（跟会话整存整取），这里只按它们画。
 */
export function WorkbenchDrawer({
  session,
  width,
  wb,
  activeTab,
  shownKind,
  plan,
  changesRev,
  browserPages,
  applyBrowserPanel,
  patchBrowserTab,
  selectBrowserPage,
  closeBrowserPage,
  openTab,
  closeTab,
  workbenchAddMenu,
  showEmpty,
  apps,
  appChoices,
  openAppTab,
  onAllApps,
  reloadApps,
  setPickSnippet,
  setSchedSnippet,
  retitleSubagent,
  previewPanelShown,
  previewWarm,
  activePreviewPath,
  hasFilesTab,
  previewPaths,
  toggleTree,
  openFromTree,
  treeMenu,
  tabMenu,
  pageMenu,
  pickAndPreview,
  treeFilterFocus,
}: {
  session: SessionInfo;
  width: number;
  wb: WorkbenchState;
  /** 激活的标签（逻辑状态）。 */
  activeTab: WorkbenchTab | null;
  /** 该渲染哪一类面板（含收起动画那一拍，见 App 的 shownKind）。 */
  shownKind: WorkbenchTab["kind"] | null;
  /** 这个会话的计划（Chat 上报）。 */
  plan: PlanState | undefined;
  changesRev: number;
  browserPages: PanelState;
  applyBrowserPanel: (s: PanelState) => void;
  patchBrowserTab: (info: TabInfo) => void;
  selectBrowserPage: (pageId: number) => void;
  closeBrowserPage: (pageId: number) => void;
  openTab: (tab: WorkbenchTab) => void;
  closeTab: (id: string) => void;
  workbenchAddMenu: (e: React.MouseEvent) => void;
  /** 空状态（"添加面板"菜单）该不该显示，含收起动画那一拍的定格。 */
  showEmpty: boolean;
  apps: AppInfo[];
  appChoices: { app: AppInfo; editing: boolean }[];
  openAppTab: (app: AppInfo) => void;
  onAllApps: () => void;
  reloadApps: () => void;
  setPickSnippet: Dispatch<SetStateAction<string | null>>;
  setSchedSnippet: Dispatch<SetStateAction<string | null>>;
  retitleSubagent: (agentId: string, title: string) => void;
  previewPanelShown: boolean;
  previewWarm: boolean;
  activePreviewPath: string | null;
  hasFilesTab: boolean;
  previewPaths: string[];
  toggleTree: () => void;
  openFromTree: (abs: string, line?: number) => void;
  treeMenu: (e: React.MouseEvent, target: TreeTarget) => void;
  /** 工作台标签 / 浏览器页面标签上右键。 */
  tabMenu: (e: React.MouseEvent, id: string) => void;
  pageMenu: (e: React.MouseEvent, pageId: number) => void;
  pickAndPreview: () => void;
  treeFilterFocus: number;
}) {
  const { t } = useT();
  return (
    <div className="drawer" style={{ width }}>
      {/* 标签栏常在（哪怕一个标签都没有）：它同时是窗口右上角那三个
          分栏开关的座位，抽屉开着的时候不能没有它。 */}
      <WorkbenchTabs
        tabs={wb.tabs}
        active={wb.active}
        pages={browserPages}
        {...(plan?.plan?.name ? { planTitle: plan.plan.name } : {})}
        onSelect={(id) => {
          const t = wb.tabs.find((x) => tabId(x) === id);
          if (t) openTab(t);
        }}
        onClose={closeTab}
        onSelectPage={selectBrowserPage}
        onClosePage={closeBrowserPage}
        onAdd={workbenchAddMenu}
        onTabMenu={tabMenu}
        onPageMenu={pageMenu}
      />
      {/* 空状态即"添加面板"菜单（Codex 同款）。只列侧边标签；
          终端停靠在底部，入口在窗口开关那一组里。 */}
      {showEmpty ? (
        <WorkbenchEmpty
          onChanges={() => openTab({ kind: "changes" })}
          onBrowser={() => openTab({ kind: "browser" })}
          onFiles={() => openTab({ kind: "files" })}
          apps={appChoices.map(({ app, editing }) => ({ id: app.id, name: app.name, editing }))}
          onApp={(id) => {
            const app = apps.find((a) => a.id === id);
            if (app) openAppTab(app);
          }}
          onAllApps={onAllApps}
        />
      ) : null}
      {/* 浏览器和改动只在前台时挂载：浏览器切走要停帧流（宿主
          不再白编码 JPEG），改动列表便宜、回来重比对一次就行。 */}
      {/* `[约束]` 这几块的 key 必须带各自的前缀，不能都用会话 id。
          它们是抽屉里的同层兄弟，React 在同层按 key 配对 —— 撞了 key
          的那两个，切换时旧的漏删、新的照建，每切一次就在面板里多叠
          一份（真出过：从预览切到 Git 改动，改动面板越攒越多）。
          会话 id 留在 key 里是为了跨会话整块重挂，各标签组互不串。 */}
      {shownKind === "browser" ? (
        <>
          <BrowserPanel
            key={`browser:${session.id}`}
            sessionId={session.id}
            panel={browserPages}
            onPanel={applyBrowserPanel}
            onPatchTab={patchBrowserTab}
            onSendToComposer={setPickSnippet}
          />
          <ScopePanel sessionId={session.id} />
        </>
      ) : null}
      {shownKind === "changes" ? (
        <GitChangesPanel
          key={`changes:${session.id}`}
          sessionId={session.id}
          refreshKey={changesRev}
        />
      ) : null}
      {/* 计划面板：画这个会话最近那份计划（Chat 上报）。只挂激活的那个，
          切走就卸 —— 内容是从条目派生的，回来重算不花什么。 */}
      {shownKind === "plan" ? (
        (() => {
          const ps = plan;
          return ps?.plan ? (
            <PlanPanel
              key={`plan:${session.id}`}
              root={session.root}
              plan={ps.plan}
              streaming={ps.streaming}
              // 模型每 Edit 一次文件、每跑完一轮，面板重读一次。
              refreshKey={`${changesRev}/${ps.edits}`}
              canBuild={ps.canBuild}
              todos={ps.todos}
            />
          ) : (
            <div className="plan-panel plan-panel-none">{t("app.workbench.planNone")}</div>
          );
        })()
      ) : null}
      {/* 子 agent 的只读会话。只挂激活的那个：切走就卸，回来重拉 ——
          一个子 agent 的会话几十 KB，重拉比保活一排轮询便宜。 */}
      {activeTab?.kind === "app" && shownKind === "app"
        ? (() => {
            const app = apps.find((a) => a.id === activeTab.appId);
            return app ? (
              <div className="wb-app">
                <AppRunner
                  key={`app:${session.id}:${app.id}`}
                  app={app}
                  surface="side"
                  refreshKey={changesRev}
                  // 挂在对话旁边：和对话里的组件一样，作为这个对话的下一条消息发出。
                  onPrompt={emitWidgetPrompt}
                  onChanged={reloadApps}
                  // 让 Riot 修：应用块和报错填进这个对话的输入框（不发送）。
                  onFix={(text) =>
                    setSchedSnippet(encodeAppForComposer({ dir: app.dir, name: app.name, text }))
                  }
                />
              </div>
            ) : (
              <div className="plan-panel plan-panel-none">{t("apps.noMatch")}</div>
            );
          })()
        : null}
      {activeTab?.kind === "subagent" && shownKind === "subagent" ? (
        <SubagentPanel
          key={`subagent:${session.id}:${activeTab.agentId}`}
          sessionId={session.id}
          agentId={activeTab.agentId}
          onTitle={(title) => retitleSubagent(activeTab.agentId, title)}
        />
      ) : null}
      {/* 预览面板显示过之后就常驻挂载（切走 display:none）：
          渲染器、滚动位置、表格列宽都留在原地，切回即所见。
          首挂必须在激活时（previewPanelShown 先成立，previewWarm
          随后才置位）—— 渲染器不能在 display:none 里做首屏适配。
          "文件"标签也落在这个面板上（active 为 null：树 + 占位）。
          跨会话仍整个重挂 —— 标签组每会话独立。 */}
      {(previewPanelShown || previewWarm) && (activePreviewPath || hasFilesTab) ? (
        <FilePreviewPanel
          key={`preview:${session.id}`}
          sessionId={session.id}
          paths={previewPaths}
          active={activePreviewPath}
          visible={previewPanelShown}
          tree={wb.tree}
          onToggleTree={toggleTree}
          refreshKey={changesRev}
          onOpen={openFromTree}
          onTreeContextMenu={treeMenu}
          onPickFromDisk={pickAndPreview}
          filterFocus={treeFilterFocus}
        />
      ) : null}
    </div>
  );
}
