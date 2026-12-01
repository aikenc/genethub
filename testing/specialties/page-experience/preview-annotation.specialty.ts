import { fetchPreview } from "../../framework/public.ts";
import type { PreviewAnnotation, PreviewReviewDraft } from "@genehub/proto";
import { writeFile } from "node:fs/promises";
import path from "node:path";
import { act, defineSpecialty, daemonEndpoint, openWorkbenchPage } from "../../framework/public.ts";

defineSpecialty({
  id: "specialty.page-experience.preview-annotation",
  title: "File Preview shares one toolbar and keeps native scrolling after HTML annotation selection",
  oracle: "Real session file links open MD/HTML; toolbar buttons align without overlap at 320/430px, menu actions remain available, real wheel/touch scroll moves the selected element and notes save through the daemon. The session review view also publishes edits and deletion, and a stale writer cannot replace a committed note",
  catches: ["annotation controls cover document", "multiple toolbar rows", "transparent layer cancels native pan", "selection stays fixed while document scrolls", "offscreen note pins to top", "annotation tap activates HTML button"],
  tags: ["page-experience", "preview-annotation"], runner: "playwright", llm: { default: "mock" },
  expectedDurationMs: 30_000, timeoutMs: 120_000, retention: true,
  resources: { environments: 1, cpu: 2, memoryMb: 1536, io: 1, browser: 1, pool: "browser" },
  surfaces: ["workbench-ui", "daemon", "asset-preview"],
  productInterfaces: ["@genehub/workbench", "preview.feedback", "session.previewAnnotations.edit"],
  requiredArtifacts: ["genet", "genehub-host-local", "genehub_guest.wasm"],
}, async t => {
  const paragraphs = Array.from({ length: 20 }, (_, n) => `<p id="paragraph-${n}" style="margin:24px 0;min-height:100px">Section ${n}: content for scrolling and annotation.</p>`).join("");
  await writeFile(path.join(t.env.workspace, "review.html"), `<!doctype html><html><head><title>Review</title></head><body style="margin:24px"><p id="stored"></p><button id="persist" onclick="localStorage.setItem('entry-identity','same-site')">Save identity</button><script>document.getElementById('stored').textContent=localStorage.getItem('entry-identity')||'empty';</script><button id="action" onclick="this.textContent='Activated'">Action</button><a href="review.md?view=raw#review-notes">Read notes</a><button id="flood" onclick="if (window.logFlood) { clearInterval(window.logFlood); window.logFlood = 0; } else window.logFlood = setInterval(() => { for (let i = 0; i < 50; i++) console.log('preview-burst-' + i); }, 20);">Start logs</button>${paragraphs}</body></html>`);
  await writeFile(path.join(t.env.workspace, "review.md"), "# Review notes\n\nFirst paragraph.\n\n| Topic | Value |\n| --- | --- |\n| Room | ABCDEFGHIJK-configuration |\n\n" + Array.from({ length: 20 }, (_, n) => `## Section ${n}\n\nContent for scrolling.\n`).join("\n"));
  const opened = await t.flows.main.openWorkspace({ openRoot: t.openRoot, lease: t.env });
  let browser: Awaited<ReturnType<typeof openWorkbenchPage>> | undefined;
  try {
    await t.flows.main.configureMockProvider(opened.client, opened.mock);
    await act(opened.client, "workspace.rename", { workspaceId: opened.workspaceId, name: "Preview regression" });
    const session = await t.flows.main.createBuiltinSession(opened.client, opened.workspaceId);
    const relativePath = `${opened.rootHandle}/review.md`;
    const asset = await fetchPreview(opened.client, opened.workspaceId, relativePath);
    const annotation: PreviewAnnotation = {
      id: "session-review-fixture",
      source: { root: { kind: "primary" }, relativePath, contentVersion: asset.metadata.version },
      target: { kind: "markdownLines", startLine: 1, endLine: 1, excerpt: "Review notes" },
      comment: "Remember this heading",
      createdAtMs: Date.now(),
    };
    let review: PreviewReviewDraft | undefined;
    const stop = opened.client.watchScope("session.previewAnnotations.get", { query: { sessionId: session } }).subscribe(value => {
      review = value;
    });
    try {
      await t.tools.waitUntil(() => review?.revision === 0, 10_000);
      const write = await act(opened.client, "session.previewAnnotations.edit", {
        operation: "upsert", sessionId: session, annotation, expectedRevision: 0,
      });
      t.assertions.assert(write === null, "the session note was not committed");
      await t.tools.waitUntil(() => review?.revision === 1 && review.annotations[0]?.id === annotation.id, 10_000);
      await t.assertions.expectProtocolCode(() => act(opened.client, "session.previewAnnotations.edit", {
        operation: "upsert", sessionId: session, annotation: { ...annotation, comment: "Stale edit" }, expectedRevision: 0,
      }), "conflict");
      await act(opened.client, "session.previewAnnotations.edit", {
        operation: "remove", sessionId: session, ids: [annotation.id],
      });
      await t.tools.waitUntil(() => review?.revision === 2 && review.annotations.length === 0, 10_000);
    } finally {
      stop();
    }
    opened.mock.script({ text: "[review.md](review.md?chat=yes#review-notes) · [review.html](review.html)" });
    await t.flows.main.sendPrompt(opened.client, session, "Show the two review files.");
    browser = await openWorkbenchPage(t.openRoot, () => daemonEndpoint(opened.daemon), opened.workspaceId, session, { viewport: { width: 430, height: 775 }, hasTouch: true, isMobile: true }, { trace: false });
    const page = browser.page;
    await act(opened.client, "session.previewAnnotations.edit", {
      operation: "upsert", sessionId: session, annotation, expectedRevision: 2,
    });
    const sessionNotes = page.getByRole("button", { name: "预览批注 · 1", exact: true });
    await sessionNotes.waitFor();
    await act(opened.client, "session.previewAnnotations.edit", {
      operation: "remove", sessionId: session, ids: [annotation.id], expectedRevision: 3,
    });
    await sessionNotes.waitFor({ state: "hidden" });
    const openFile = async (name: string) => {
      await page.getByRole("link", { name, exact: true }).first().click();
      await page.getByRole("dialog", { name: "文件预览", exact: true }).waitFor();
      await page.getByRole("button", { name: "反馈", exact: true }).waitFor();
    };
    const checkRow = async () => {
      const header = page.getByLabel("预览工具栏", { exact: true });
      const boxes = await header.locator("button:visible, summary:visible").evaluateAll(nodes => nodes.map(node => {
        const r = node.getBoundingClientRect(); return { name: node.getAttribute("aria-label") ?? node.textContent, x: r.x, y: r.y, width: r.width, height: r.height };
      }));
      t.assertions.assert(boxes.length >= 4 && Math.max(...boxes.map(b => b.y + b.height / 2)) - Math.min(...boxes.map(b => b.y + b.height / 2)) < 3, `Preview controls are not on one row: ${JSON.stringify(boxes)}`);
      for (const [i, box] of boxes.entries()) for (const other of boxes.slice(i + 1))
        t.assertions.assert(box.x + box.width <= other.x + 1 || other.x + other.width <= box.x + 1, `Preview controls overlap: ${JSON.stringify({ viewport: page.viewportSize(), box, other, boxes })}`);
      const geometry = await header.evaluate(node => ({ width: node.clientWidth, scrollWidth: node.scrollWidth, height: node.getBoundingClientRect().height }));
      t.assertions.assert(geometry.scrollWidth <= geometry.width + 1 && geometry.height < 50, `toolbar geometry: ${JSON.stringify(geometry)} controls=${JSON.stringify(boxes)}`);
    };
    await openFile("review.md");
    await page.getByRole("button", {name: "预览信息", exact: true}).click();
    await page.getByRole("complementary", {name: "预览信息"}).getByText(/review\.md\?chat=yes/).waitFor();
    await page.getByRole("button", {name: "关闭信息", exact: true}).click();
    for (const width of [320, 430]) { await page.setViewportSize({ width, height: 775 }); await checkRow(); }
    const heading = page.getByRole("heading", { name: "Review notes", exact: true });
    const header = await page.getByLabel("预览工具栏", { exact: true }).boundingBox();
    t.assertions.assert((await heading.boundingBox())!.y >= header!.y + header!.height, "MD controls cover the heading");
    await page.getByRole("button", {name: "预览信息", exact: true}).click();
    const reader = page.getByLabel("预览字号");
    await reader.selectOption("xlarge");
    const font = await heading.evaluate(node => parseFloat(getComputedStyle(node).fontSize));
    await reader.selectOption("xsmall");
    t.assertions.assert(await heading.evaluate(node => parseFloat(getComputedStyle(node).fontSize)) < font, "reader size did not affect Markdown");
    await reader.selectOption("system");
    await page.getByRole("button", {name: "关闭信息", exact: true}).click();
    await page.getByRole("button", { name: "反馈", exact: true }).click();
    await page.getByRole("button", { name: "点选批注", exact: true }).click();
    const noteBox = page.getByRole("textbox", { name: "批注", exact: true });
    await page.getByRole("cell", { name: "ABCDEFGHIJK-configuration" }).click();
    await page.getByText(/第 2 列 ·「ABCDEFGHIJ」/).waitFor();
    await noteBox.fill("Cell note");
    await page.getByRole("button", { name: "添加批注", exact: true }).click();
    const tableRow = page.getByRole("row").filter({ hasText: "ABCDEFGHIJK-configuration" });
    await tableRow.getByRole("button", { name: "选整行" }).click();
    await noteBox.fill("Row note");
    await page.getByRole("button", { name: "添加批注", exact: true }).click();
    await tableRow.getByRole("button", { name: "查看单元格批注" }).waitFor();
    await tableRow.getByRole("button", { name: "查看行批注" }).waitFor();
    await page.getByRole("button", { name: "完成批注", exact: true }).click();
    await page.getByRole("button", { name: "返回对话", exact: true }).click();
    await openFile("review.html");
    const frame = page.frameLocator('iframe[title="HTML 文件预览"]');
    await frame.locator("#paragraph-0").waitFor();
    await frame.locator("#persist").click();
    for (const uiScale of ["xsmall", "small", "medium", "large", "xlarge"]) {
      await page.evaluate(scale => { document.documentElement.dataset.uiScale = scale; }, uiScale);
      const outer = (await page.locator('iframe[title="HTML 文件预览"]').boundingBox())!;
      const inner = await frame.locator("body").evaluate(() => ({ width: innerWidth, height: innerHeight }));
      t.assertions.assert(Math.abs(outer.width - inner.width) <= 3 && Math.abs(outer.height - inner.height) <= 3,
        `preview viewport was scaled at ${uiScale}: ${JSON.stringify({outer, inner})}`);
    }
    await page.evaluate(() => { delete document.documentElement.dataset.uiScale; });
    await frame.locator("#flood").click();
    await page.getByRole("button", { name: "反馈", exact: true }).click();
    await page.getByRole("button", { name: "运行日志", exact: true }).click();
    await page.getByText(/preview-burst-/).first().waitFor();
    await page.getByRole("button", { name: "暂停更新", exact: true }).click();
    const log = page.getByLabel("反馈与日志");
    const frozenLogs = await log.innerText();
    await page.waitForTimeout(550);
    t.assertions.assert(await log.innerText() === frozenLogs, "the paused log list still changed");
    const capture = page.waitForEvent("download");
    await page.getByRole("button", { name: "导出日志", exact: true }).click();
    t.assertions.assert((await capture).suggestedFilename() === "preview-runtime.jsonl", "log export did not download JSONL");
    await page.getByRole("button", { name: "意见", exact: true }).click();
    await page.getByRole("button", { name: "关闭反馈面板", exact: true }).click();
    await frame.locator("#flood").click();
    for (const width of [320, 430]) { await page.setViewportSize({ width, height: 775 }); await checkRow(); }
    t.assertions.assert(!(await page.getByRole("button", { name: "截图", exact: true }).isVisible()), "low frequency action remains on toolbar");
    t.assertions.assert(await page.getByRole("button", { name: "分享", exact: true }).isVisible(), "share stays on the toolbar");
    t.assertions.assert(await page.getByLabel("预览工具栏", { exact: true }).getByLabel(/^本地服务：/).count() === 0, "service status stays on the toolbar");
    await page.getByLabel("采集", { exact: true }).click();
    for (const name of ["截图", "开始录制", "保存运行产物"])
      t.assertions.assert(await page.getByRole("button", { name, exact: true }).isVisible(), `menu omitted ${name}`);
    t.assertions.assert(await page.getByText("日志已开始记录", { exact: true }).count() === 0, "overflow menu still shows the log status");
    t.assertions.assert(await page.getByText(/日志 \d+ · 现场/).count() === 0, "overflow menu still shows log counts");
    t.assertions.assert(!(await page.getByRole("button", { name: "保存运行产物", exact: true }).evaluate(node => (node as HTMLElement).className.includes("bg-accent"))), "save action still uses the accent fill");
    await page.keyboard.press("Escape");
    await page.getByRole("button", { name: "预览信息", exact: true }).click();
    await page.getByText("这个文件没有登记本地服务。", { exact: true }).waitFor();
    t.assertions.assert(await page.getByText("这个文件没有登记本地服务。", { exact: true }).isVisible(), "absent service hides its reason");
    t.assertions.assert(await page.getByRole("button", { name: "重新连接", exact: true }).isVisible(), "preview info omitted recheck");
    t.assertions.assert(!await page.getByText("服务登记不可用，请检查运行状态与 services 授权。").isVisible(), "service failure still occupies a content row");
    await page.keyboard.press("Escape");
    t.assertions.assert(!await page.getByRole("complementary", { name: "预览信息", exact: true }).isVisible(), "Escape left preview info open");
    t.assertions.assert(await page.getByRole("dialog", { name: "文件预览", exact: true }).isVisible(), "Escape from menu minimized Preview");
    const annotationBefore = (await page.getByRole("button", { name: "反馈", exact: true }).boundingBox())!;
    const overflowBefore = (await page.getByLabel("采集", { exact: true }).boundingBox())!;
    t.assertions.assert(annotationBefore.x < overflowBefore.x, "annotation starts to the right of overflow");
    await page.getByRole("button", { name: "反馈", exact: true }).click();
    await page.getByRole("button", { name: "点选批注", exact: true }).click();
    const annotationAfter = (await page.getByLabel("完成批注", { exact: true }).boundingBox())!;
    const overflowAfter = (await page.getByLabel("采集", { exact: true }).boundingBox())!;
    t.assertions.assert(annotationAfter.x < overflowAfter.x, "starting annotation reordered the toolbar");
    await page.setViewportSize({ width: 320, height: 775 });
    await checkRow();
    await page.setViewportSize({ width: 430, height: 775 });
    await frame.locator("#action").click();
    await page.getByRole("textbox", { name: "批注", exact: true }).waitFor();
    t.assertions.assert(await frame.locator("#action").innerText() === "Action", "annotation tap activated HTML application");
    await frame.locator("#paragraph-0").click();
    const selected = page.getByLabel("选中批注元素", { exact: true });
    await selected.waitFor();
    const before = await frame.locator("body").evaluate(() => scrollY);
    const box = (await frame.locator("#paragraph-0").boundingBox())!;
    await page.mouse.move(box.x + 40, box.y + 20);
    await page.mouse.wheel(0, 110);
    await t.tools.waitUntil(async () => (await frame.locator("body").evaluate(() => scrollY)) > before + 50, 5000);
    await t.tools.waitUntil(async () => {
      const top = await frame.locator("#paragraph-0").evaluate(node => node.getBoundingClientRect().top);
      return Math.abs(parseFloat(await selected.evaluate(node => (node as HTMLElement).style.top)) - top) < 2;
    }, 5000);
    // A browser touch gesture must move the document without becoming a new pick.
    const cdp = await browser.context.newCDPSession(page);
    const iframeBox = (await page.locator('iframe[title="HTML 文件预览"]').boundingBox())!;
    const touchY = iframeBox.y + Math.min(300, iframeBox.height / 2);
    const touchX = iframeBox.x + 90;
    const touchBefore = await frame.locator("body").evaluate(() => scrollY);
    await cdp.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [{ x: touchX, y: touchY }] });
    for (let n = 1; n <= 6; n++) {
      await cdp.send("Input.dispatchTouchEvent", { type: "touchMove", touchPoints: [{ x: touchX, y: touchY - n * 22 }] });
      await new Promise(resolve => setTimeout(resolve, 20));
    }
    await cdp.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
    await t.tools.waitUntil(async () => (await frame.locator("body").evaluate(() => scrollY)) > touchBefore + 50, 5000);
    await cdp.detach();
    await page.getByRole("textbox", { name: "批注", exact: true }).fill("Keep this section readable");
    await page.getByRole("button", { name: "添加批注", exact: true }).click();
    await page.getByRole("button", { name: "完成批注", exact: true }).click();
    await page.getByRole("button", { name: "反馈", exact: true }).click();
    await page.getByRole("button", { name: "写反馈", exact: true }).click();
    await page.getByRole("dialog", { name: "预览反馈", exact: true }).waitFor();
    await page.getByText("Keep this section readable", { exact: true }).waitFor();
    await page.getByRole("button", { name: "提交反馈", exact: true }).click();
    const receipt = page.getByRole("textbox", { name: "可复制的预览反馈", exact: true });
    await receipt.waitFor();
    const id = (await receipt.inputValue()).match(/pf_[a-f0-9]{32}/)![0];
    const saved = await act(opened.client, "preview.feedback", { workspaceId: "", operation: {kind: "read", id} });
    t.assertions.assert(saved.kind === "receipt" && saved.data.annotations.some(note => note.comment === "Keep this section readable" && note.target.kind === "htmlElement" && note.target.selector === "p#paragraph-0"), "selected HTML note was not persisted in file feedback");
    await page.getByRole("button", { name: "关闭反馈", exact: true }).click();
    t.assertions.assert(await page.getByRole("button", { name: "查看批注", exact: true }).count() === 0, "offscreen note stuck to viewport top");
    await frame.locator("#action").click();
    t.assertions.assert(await frame.locator("#action").innerText() === "Activated", "browse mode did not restore HTML interaction");
    await frame.getByRole("link", {name: "Read notes"}).click();
    await page.getByRole("heading", {name: "Review notes", exact: true}).waitFor().catch(() => {
      throw new Error("HTML to Markdown navigation did not render the target in the original viewer");
    });
    const popupEvent = page.waitForEvent("popup");
    await page.getByRole("button", {name: "新窗口打开", exact: true}).click();
    const popup = await popupEvent;
    await popup.getByRole("heading", {name: "Review notes", exact: true}).waitFor().catch(async () => {
      const url = new URL(popup.url());
      throw new Error(`Popout did not render the current Markdown: route=${url.pathname.replace(/m_[a-f0-9]+/, "[machine]")} query=${url.searchParams.get("docQuery")} body=${(await popup.locator("body").innerText()).slice(0, 1500)}`);
    });
    t.assertions.assert(new URL(popup.url()).searchParams.get("docQuery") === "?view=raw", "popout lost the current document query");
    t.assertions.assert(await page.getByRole("dialog", {name: "文件预览", exact: true}).isVisible(), "external open minimized the original preview");
    await popup.close();
    if (saved.kind !== "receipt") throw new Error("saved receipt missing");
    await page.getByRole("button", {name: "返回对话", exact: true}).click();
    opened.mock.script({text: `[Open feedback record](${saved.data.workspacePath})`});
    await t.flows.main.sendPrompt(opened.client, session, "Show the saved feedback record.");
    await page.getByRole("link", {name: "Open feedback record", exact: true}).click();
    await page.getByRole("dialog", {name: "文件预览", exact: true}).getByText(/Keep this section readable/).waitFor();
    await page.getByRole("button", {name: "返回对话", exact: true}).click();
    await page.getByRole("button", {name: "当前项目", exact: true}).click();
    await page.getByRole("button", {name: "项目菜单", exact: true}).click();
    await page.getByRole("menuitem", {name: "文件", exact: true}).click();
    const tree = page.getByRole("tree", {name: "文件树", exact: true}); await tree.waitFor();
    if (!await tree.getByRole("treeitem", {name: "review.html", exact: true}).count()) await tree.getByRole("treeitem", {expanded: false}).first().click();
    await tree.getByRole("treeitem", {name: "review.html", exact: true}).click();
    await frame.locator("#stored").getByText("same-site", {exact: true}).waitFor();
    await page.screenshot({ path: path.join(process.env.TESTCTL_BROWSER_ARTIFACTS!, "preview-toolbar-430.png") });
    t.note("Real session MD/H5 links, 320/430px toolbar, menu, wheel/touch, moving selection, daemon note save and browse restore passed; Chromium, not real iPhone WebKit.");
  } finally { await browser?.close(); opened.client.close(); opened.daemon.stop(); await opened.mock.stop(); }
});
