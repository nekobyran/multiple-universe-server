(function () {
  "use strict";

  var state = {
    token: "",
    target: "",
    archiveBytes: null,
    archiveSummary: null,
    matches: false,
    busy: false
  };

  var notice = document.getElementById("notice");
  var player = document.getElementById("player");
  var exportButton = document.getElementById("export");
  var refreshButton = document.getElementById("refresh");
  var fileInput = document.getElementById("file");
  var chooseButton = document.getElementById("choose");
  var summary = document.getElementById("summary");
  var confirmButton = document.getElementById("confirm");
  var undoButton = document.getElementById("undo");
  var undoHint = document.getElementById("undo-hint");

  function message(text, kind) {
    notice.textContent = text;
    notice.className = "notice" + (kind ? " " + kind : "");
  }

  function setBusy(busy) {
    state.busy = busy;
    exportButton.disabled = busy || !state.target;
    refreshButton.disabled = busy;
    chooseButton.disabled = busy;
    confirmButton.disabled = busy || !state.matches || !state.archiveBytes;
  }

  function accessKey() {
    try {
      if (window.LocalAdmin && typeof window.LocalAdmin.getAccessKey === "function") {
        return window.LocalAdmin.getAccessKey() || "";
      }
    } catch (error) {
      return "";
    }
    return "";
  }

  async function request(path, options) {
    var settings = options || {};
    settings.headers = Object.assign({}, settings.headers || {}, {
      Authorization: "Bearer " + state.token
    });
    var response = await fetch(path, settings);
    var contentType = response.headers.get("content-type") || "";
    if (contentType.indexOf("application/json") !== -1) {
      var payload = await response.json();
      if (!response.ok) {
        var detail = payload
          ? payload.code || (payload.error && (payload.error.code || payload.error.message)) || payload.message
          : "";
        throw new Error(detail || ("HTTP " + response.status));
      }
      return payload;
    }
    if (!response.ok) {
      throw new Error("HTTP " + response.status);
    }
    return response;
  }

  async function loadPlayers() {
    var payload = await request("/api/players?limit=200");
    player.innerHTML = "";
    if (!payload.items || !payload.items.length) {
      state.target = "";
      setBusy(false);
      message("没有可备份的本机玩家。", "error");
      return;
    }
    payload.items.forEach(function (item) {
      var option = document.createElement("option");
      option.value = String(item.id);
      option.textContent = String(item.name || "玩家") + " · " + String(item.id);
      player.appendChild(option);
    });
    state.target = player.value;
    setBusy(false);
    message("请选择玩家，然后导出或导入完整档。");
    await resetImport();
    await loadUndo();
  }

  async function resetImport() {
    state.archiveBytes = null;
    state.archiveSummary = null;
    state.matches = false;
    fileInput.value = "";
    summary.className = "summary";
    summary.innerHTML = "";
    confirmButton.disabled = true;
  }

  function summaryNode(label, value) {
    var wrapper = document.createElement("div");
    var term = document.createElement("dt");
    var description = document.createElement("dd");
    term.textContent = label;
    description.textContent = String(value);
    wrapper.appendChild(term);
    wrapper.appendChild(description);
    return wrapper;
  }

  function showSummary(payload) {
    var archive = payload.archive;
    summary.innerHTML = "";
    var title = document.createElement("strong");
    title.textContent = archive.player_name + " · " + archive.player_id;
    summary.appendChild(title);
    var details = document.createElement("dl");
    details.appendChild(summaryNode("蓝图", archive.blueprints));
    details.appendChild(summaryNode("车库设置", archive.game_settings));
    details.appendChild(summaryNode("持有物品", archive.owned_items));
    details.appendChild(summaryNode("生涯/引导", archive.stages + " / " + archive.guides));
    details.appendChild(summaryNode("派对地图", archive.party_maps));
    details.appendChild(summaryNode("派对编辑", archive.party_editors));
    summary.appendChild(details);
    summary.className = "summary visible";
  }

  function basenameFor(playerId) {
    return "player-" + playerId + ".wxsave";
  }

  function toBase64(buffer) {
    var bytes = new Uint8Array(buffer);
    var binary = "";
    var step = 0x8000;
    for (var offset = 0; offset < bytes.length; offset += step) {
      binary += String.fromCharCode.apply(null, bytes.subarray(offset, Math.min(offset + step, bytes.length)));
    }
    return btoa(binary);
  }

  async function exportArchive() {
    if (!state.target || state.busy) return;
    setBusy(true);
    message("正在生成并独立校验完整档…");
    try {
      var response = await request("/api/players/" + encodeURIComponent(state.target) + "/archive");
      var buffer = await response.arrayBuffer();
      var name = basenameFor(state.target);
      if (window.LocalAdmin && typeof window.LocalAdmin.saveBytes === "function") {
        if (!window.LocalAdmin.saveBytes(name, toBase64(buffer))) {
          throw new Error("无法打开保存位置");
        }
        message("已选择保存位置，写入完成后会再次提示。");
      } else {
        var link = document.createElement("a");
        var url = URL.createObjectURL(new Blob([buffer], { type: "application/gzip" }));
        link.href = url;
        link.download = name;
        document.body.appendChild(link);
        link.click();
        link.remove();
        setTimeout(function () { URL.revokeObjectURL(url); }, 30000);
        message("完整档已交给浏览器下载。", "ok");
      }
    } catch (error) {
      message("导出失败：" + error.message, "error");
    } finally {
      setBusy(false);
    }
  }

  async function inspectFile() {
    if (!state.target || state.busy) return;
    var file = fileInput.files && fileInput.files[0];
    if (!file) return;
    if (file.size <= 0 || file.size > 16 * 1024 * 1024) {
      message("文件必须大于 0 且不超过 16 MiB。", "error");
      await resetImport();
      return;
    }
    setBusy(true);
    message("正在完整校验文件，不会写入当前存档…");
    try {
      var buffer = await file.arrayBuffer();
      var payload = await request(
        "/api/players/" + encodeURIComponent(state.target) + "/archive/inspect",
        {
          method: "POST",
          headers: { "Content-Type": "application/octet-stream" },
          body: buffer
        }
      );
      state.archiveBytes = new Uint8Array(buffer);
      state.archiveSummary = payload.archive;
      state.matches = Boolean(payload.matches_target);
      showSummary(payload);
      if (state.matches) {
        message("校验通过。确认后将先保留当前档，再替换所选玩家进度。", "ok");
      } else {
        message("拒绝导入：完整档属于玩家 " + payload.archive.player_id +
          "，与当前玩家 " + payload.target_player_id + " 不一致。", "error");
      }
    } catch (error) {
      await resetImport();
      message("坏档已拒绝：" + error.message, "error");
    } finally {
      setBusy(false);
    }
  }

  async function importArchive() {
    if (!state.archiveBytes || !state.matches || state.busy) return;
    var archive = state.archiveSummary;
    var ok = window.confirm(
      "确认导入 " + archive.player_name + "（" + archive.player_id + "）的完整档？\n\n" +
      "将替换该玩家当前进度；系统会先自动保留导入前副本，可随后撤销。"
    );
    if (!ok) return;
    setBusy(true);
    message("正在导入；写入前后都会校验…");
    try {
      var payload = await request(
        "/api/players/" + encodeURIComponent(state.target) + "/archive/import?confirmed=true",
        {
          method: "POST",
          headers: { "Content-Type": "application/octet-stream" },
          body: state.archiveBytes
        }
      );
      message("导入完成，已保留撤销副本 " + (payload.rollback_file || "。"), "ok");
      await resetImport();
      await loadUndo();
    } catch (error) {
      message("导入失败，当前档未被替换：" + error.message, "error");
    } finally {
      setBusy(false);
    }
  }

  async function loadUndo() {
    if (!state.target) return;
    undoButton.disabled = true;
    undoHint.textContent = "正在检查可撤销副本…";
    try {
      var payload = await request("/api/players/" + encodeURIComponent(state.target) + "/archive/undo");
      if (!payload.available) {
        undoHint.textContent = "尚无该玩家的导入前副本。";
        return;
      }
      var rollback = payload.rollback;
      undoHint.textContent = "可用副本：" + rollback.file + "，包含 " +
        rollback.summary.blueprints + " 个蓝图、 " + rollback.summary.stages + " 条关卡进度。";
      undoButton.disabled = false;
    } catch (error) {
      undoHint.textContent = "无法读取撤销副本：" + error.message;
    }
  }

  async function undoLast() {
    if (!state.target || state.busy) return;
    var ok = window.confirm("确认恢复导入前状态？当前进度会被替换，已保留的撤销副本不会删除。");
    if (!ok) return;
    setBusy(true);
    message("正在校验并恢复导入前完整档…");
    try {
      var payload = await request(
        "/api/players/" + encodeURIComponent(state.target) + "/archive/undo?confirmed=true",
        { method: "POST" }
      );
      message("已恢复导入前状态，来源 " + payload.restored_file + "。", "ok");
      await loadUndo();
    } catch (error) {
      message("撤销失败，当前档未替换：" + error.message, "error");
    } finally {
      setBusy(false);
    }
  }

  player.addEventListener("change", function () {
    state.target = player.value;
    setBusy(false);
    resetImport().then(loadUndo);
  });
  exportButton.addEventListener("click", exportArchive);
  refreshButton.addEventListener("click", function () {
    if (!state.busy) loadPlayers().catch(function (error) {
      message("读取玩家失败：" + error.message, "error");
    });
  });
  chooseButton.addEventListener("click", function () {
    if (!state.busy) fileInput.click();
  });
  fileInput.addEventListener("change", inspectFile);
  confirmButton.addEventListener("click", importArchive);
  undoButton.addEventListener("click", undoLast);

  window.LocalSaveResult = function (ok, text) {
    message(ok ? "完整档已保存。" : "保存失败：" + text, ok ? "ok" : "error");
    setBusy(false);
  };

  state.token = accessKey();
  if (!state.token) {
    message("请从这个应用内的“本机管理”打开本页。", "error");
    return;
  }
  loadPlayers().catch(function (error) {
    message("初始化失败：" + error.message, "error");
    setBusy(false);
  });
}());
