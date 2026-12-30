(() => {
  'use strict';

  const SESSION_KEY = 'astracraft.admin.session';
  const state = {
    token: '',
    me: null,
    overview: null,
    busy: false,
    toastTimer: 0,
  };

  const byId = (id) => document.getElementById(id);
  const canWrite = () => Boolean(state.me?.permissions?.content);

  function make(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text !== undefined && text !== null) node.textContent = String(text);
    return node;
  }

  function append(parent, ...children) {
    for (const child of children) {
      if (child === null || child === undefined) continue;
      parent.append(child);
    }
    return parent;
  }

  function chip(text, tone = '') {
    return make('span', `chip ${tone}`.trim(), text);
  }

  function button(text, tone = '', onClick, options = {}) {
    const node = make('button', `button ${tone}`.trim(), text);
    node.type = 'button';
    if (options.write) node.dataset.write = 'true';
    if (options.title) node.title = options.title;
    if (onClick) node.addEventListener('click', onClick);
    return node;
  }

  function toast(message, isError = false) {
    const node = byId('toast');
    node.textContent = message;
    node.className = `toast${isError ? ' error' : ''}`;
    node.hidden = false;
    window.clearTimeout(state.toastTimer);
    state.toastTimer = window.setTimeout(() => {
      node.hidden = true;
    }, isError ? 6500 : 3500);
  }

  function apiError(payload, status) {
    const message = typeof payload?.message === 'string'
      ? payload.message
      : `请求失败（HTTP ${status}）`;
    const lines = [message];
    if (Array.isArray(payload?.missing) && payload.missing.length) {
      lines.push(`缺少：${payload.missing.join('；')}`);
    }
    if (Array.isArray(payload?.conflicts) && payload.conflicts.length) {
      lines.push(`冲突：${payload.conflicts.join('；')}`);
    }
    const error = new Error(lines.join('\n'));
    error.payload = payload;
    error.status = status;
    return error;
  }

  async function api(path, options = {}) {
    const headers = new Headers(options.headers || {});
    headers.set('Accept', 'application/json');
    if (state.token) headers.set('Authorization', `Bearer ${state.token}`);
    let body = options.body;
    if (body !== undefined && typeof body !== 'string' && !(body instanceof FormData)) {
      headers.set('Content-Type', 'application/json');
      body = JSON.stringify(body);
    }
    const response = await fetch(path, {
      method: options.method || 'GET',
      headers,
      body,
      cache: 'no-store',
    });
    let payload = null;
    const text = await response.text();
    if (text) {
      try {
        payload = JSON.parse(text);
      } catch {
        payload = null;
      }
    }
    if (response.status === 401) {
      clearSession();
      showAuth('管理员会话已失效，请重新连接。');
      throw apiError({ message: '管理员会话已失效，请重新连接。' }, 401);
    }
    if (!response.ok) throw apiError(payload, response.status);
    return payload;
  }

  function embeddedAccessKey() {
    if (window.location.origin !== 'http://127.0.0.1:59114') return '';
    try {
      const bridge = window.LocalAdmin;
      if (!bridge || typeof bridge.getAccessKey !== 'function') return '';
      return String(bridge.getAccessKey() || '').trim();
    } catch {
      return '';
    }
  }

  function clearSession() {
    state.token = '';
    state.me = null;
    state.overview = null;
    sessionStorage.removeItem(SESSION_KEY);
  }

  function showAuth(message = '') {
    byId('authPanel').hidden = false;
    byId('workspace').hidden = true;
    byId('refreshButton').hidden = true;
    byId('signOutButton').hidden = true;
    byId('authHint').textContent = message;
    byId('connectButton').disabled = false;
    byId('tokenInput').focus();
  }

  function showWorkspace() {
    byId('authPanel').hidden = true;
    byId('workspace').hidden = false;
    byId('refreshButton').hidden = false;
    byId('signOutButton').hidden = false;
  }

  async function connect(rawToken, quiet = false) {
    const token = String(rawToken || '').trim();
    if (!token) {
      showAuth('请输入管理员 Token 或导入管理访问文件。');
      return false;
    }
    byId('connectButton').disabled = true;
    byId('authHint').textContent = '正在核对管理员身份…';
    try {
      const response = await fetch('/api/admin/me', {
        headers: { Authorization: `Bearer ${token}`, Accept: 'application/json' },
        cache: 'no-store',
      });
      let profile = null;
      try {
        profile = await response.json();
      } catch {
        profile = null;
      }
      if (!response.ok) {
        if (!quiet) byId('authHint').textContent = profile?.message || '管理员 Token 无效。';
        byId('connectButton').disabled = false;
        return false;
      }
      state.token = token;
      state.me = profile;
      sessionStorage.setItem(SESSION_KEY, token);
      byId('tokenInput').value = '';
      byId('authHint').textContent = '';
      showWorkspace();
      await loadOverview();
      return true;
    } catch (error) {
      if (!quiet) byId('authHint').textContent = `无法连接管理接口：${error.message}`;
      byId('connectButton').disabled = false;
      return false;
    }
  }

  function signOut() {
    clearSession();
    showAuth('已退出模组工作台会话。');
  }

  async function loadOverview() {
    try {
      const overview = await api('/api/workbench-mods');
      state.overview = overview;
      render();
    } catch (error) {
      if (error.status !== 401) toast(error.message, true);
      renderAlerts(error.message);
    }
  }

  function roleLabel(role) {
    if (role === 'owner') return '所有者';
    if (role === 'admin') return '管理员';
    if (role === 'moderator') return '版主';
    return role || '未知角色';
  }

  function render() {
    const overview = state.overview;
    if (!overview) return;
    byId('identityChip').textContent = `${state.me?.actor || '管理账户'} · ${roleLabel(state.me?.role)} · ${canWrite() ? '可管理' : '只读'}`;
    byId('runtimeVersionChip').textContent = `runtime ${overview.runtime_version || '?'}`;
    byId('metricInstalled').textContent = String(overview.installed_count ?? 0);
    byId('metricSelected').textContent = `已解析 ${(overview.selected || []).length} 个`;
    byId('metricReady').textContent = overview.ok ? '可入服' : '需处理';
    byId('metricServer').textContent = `服务器标识 ${overview.server || 'local'}`;
    const home = overview.custom_home || {};
    byId('metricHome').textContent = home.configured ? '已自定义' : '默认';
    byId('metricHomeMode').textContent = `入口模式 ${home.startup_mode || 'both'}`;
    byId('metricServices').textContent = String((overview.services || []).length);
    byId('metricUploadPolicy').textContent = '声明式 · 不执行上传代码';

    renderAlerts();
    renderPackages();
    renderHome();
    renderRequirements();
    renderServerUi();
    renderServices();
    renderArtifacts();
    applyPermissions();
  }

  function clear(node) {
    while (node.firstChild) node.removeChild(node.firstChild);
  }

  function renderAlerts(errorText = '') {
    const region = byId('alertRegion');
    clear(region);
    const overview = state.overview;
    const addAlert = (tone, title, items = []) => {
      const box = make('div', `alert ${tone}`);
      append(box, make('strong', '', title));
      if (items.length) {
        const list = make('ul');
        for (const item of items) append(list, make('li', '', item));
        append(box, list);
      }
      append(region, box);
    };
    if (errorText) addAlert('error', '加载或操作失败', [errorText]);
    if (!overview) return;
    if (overview.deployment?.error) {
      addAlert('error', '交付产物生成失败', [overview.deployment.error]);
    }
    if (Array.isArray(overview.conflicts) && overview.conflicts.length) {
      addAlert('error', '依赖或能力核对未通过', overview.conflicts);
    }
    if (Array.isArray(overview.missing) && overview.missing.length) {
      addAlert('warning', '还缺少依赖或配套包', overview.missing);
    }
    if (Array.isArray(overview.warnings) && overview.warnings.length) {
      addAlert('warning', '配置提示', overview.warnings.map((item) => item.message || JSON.stringify(item)));
    }
    if (Array.isArray(overview.storage_issues) && overview.storage_issues.length) {
      addAlert('warning', '有已跳过的问题包文件', overview.storage_issues.map((item) => `${item.file}: ${item.message}`));
    }
  }

  function formatValue(value) {
    if (value === null || value === undefined) return '无';
    if (typeof value === 'string') return value;
    if (typeof value === 'boolean') return value ? '是' : '否';
    if (Array.isArray(value)) {
      return value.length ? value.map((item) => formatValue(item)).join('、') : '无';
    }
    if (typeof value === 'object') return JSON.stringify(value);
    return String(value);
  }

  function formatDependencies(list) {
    if (!Array.isArray(list) || !list.length) return '无';
    return list.map((item) => {
      if (typeof item === 'string') return item;
      const id = item.mod_id || item.id || item.name || '?';
      const req = item.version_req || item.req || item.version || '*';
      return `${id} ${req}`;
    }).join('；');
  }

  function formatCapabilities(list) {
    if (!Array.isArray(list) || !list.length) return '无';
    return list.map((item) => {
      if (typeof item === 'string') return item;
      const id = item.id || item.capability || '?';
      const protocol = item.protocol_version ?? '?';
      const required = item.required_on_join ? ' · 入服必装' : '';
      return `${id}@协议${protocol}${required}`;
    }).join('；');
  }

  function renderPackages() {
    const overview = state.overview;
    const list = byId('packagesList');
    const empty = byId('packagesEmpty');
    clear(list);
    const items = Array.isArray(overview.installed) ? overview.installed : [];
    empty.hidden = items.length > 0;
    byId('clearSelectionButton').disabled = !(overview.enabled || []).length;
    byId('clearSelectionButton').dataset.write = 'true';
    for (const item of items) {
      const modId = item.mod_id || '';
      const version = item.version || '';
      const card = make('article', `package-card${item.enabled ? ' is-enabled' : ''}`);
      const top = make('div', 'package-top');
      const titleWrap = make('div');
      const title = make('div', 'package-title');
      append(title, make('strong', '', item.name || modId), chip(version || '?'));
      append(titleWrap, title, make('div', 'package-id', `${modId} · ${item.author || '未署名'}`));
      const chips = make('div', 'chip-row');
      append(chips, chip(`加载端 ${item.side || '?'}`, 'primary'));
      if (item.required_on_join) append(chips, chip('入服必装'));
      if (item.requires_peer) append(chips, chip('需要配套能力'));
      if (item.enabled) append(chips, chip('已设为本服根包', 'primary'));
      if (item.selected) append(chips, chip('当前已解析启用', 'good'));
      if (item.dependency_only) append(chips, chip('作为依赖自动启用', 'warn'));
      if (!item.selected && !item.enabled) append(chips, chip('未启用'));
      append(titleWrap, chips);
      append(top, titleWrap);

      const actions = make('div', 'package-actions');
      if (item.enabled) {
        actions.append(button('停用', 'outlined', () => setPackageEnabled(modId, version, false), { write: true }));
      } else {
        actions.append(button(item.selected ? '设为本服根包' : '启用', 'tonal', () => setPackageEnabled(modId, version, true), { write: true }));
      }
      const deleteButton = button('删除', 'text danger', () => removePackage(modId, version), {
        write: true,
        title: item.selected || item.enabled ? '请先停用并解除依赖后再删除' : '删除这个已安装版本',
      });
      const locked = Boolean(item.selected || item.enabled);
      deleteButton.dataset.selectedLocked = String(locked);
      deleteButton.disabled = locked;
      actions.append(deleteButton);
      append(top, actions);
      append(card, top);

      const meta = make('dl', 'package-meta');
      const addMeta = (label, value) => {
        const wrap = make('div');
        append(wrap, make('dt', '', label), make('dd', '', value));
        append(meta, wrap);
      };
      addMeta('依赖', formatDependencies(item.dependencies));
      addMeta('能力声明', formatCapabilities(item.capabilities));
      addMeta('能力需求', formatCapabilities(item.requires_capabilities || item.required_capabilities || []));
      addMeta('内容入口', `${(item.entries || []).length} 个 · ${(item.entries || []).map((entry) => entry.kind || entry.type || '?').join('、') || '无'}`);
      addMeta('运行范围', item.runtime_range || '*');
      addMeta('来源 / 发布范围', `${item.source || 'server'} / ${item.publish_scope || 'server'}`);
      append(card, meta);

      const details = make('details', 'json-details');
      append(details, make('summary', '', '查看声明清单'));
      const pre = make('pre', '', JSON.stringify(item, null, 2));
      append(details, pre);
      append(card, details);
      append(list, card);
    }
  }

  function renderHome() {
    const home = state.overview.custom_home || {};
    const summary = byId('homeSummary');
    clear(summary);
    const stateChip = byId('homeStateChip');
    stateChip.textContent = home.configured ? '已配置自定义主页' : '默认入口';
    stateChip.className = `chip ${home.configured ? 'good' : ''}`.trim();
    const modeText = {
      main: '主界面',
      lobby: '直进联机大厅',
      both: '主界面与大厅共存',
    }[home.startup_mode] || home.startup_mode || 'both';
    const overviewChips = make('div', 'chip-row');
    append(overviewChips, chip(`入口模式 ${modeText}`, 'primary'), chip(`必装客户端包 ${(home.required_on_join || []).length}`));
    append(summary, overviewChips);
    if (!home.configured) {
      append(summary, make('div', 'inline-empty', '当前没有自定义主页声明，沿用默认入口设置。启用带 custom_home 入口的客户端包后会在此预览。'));
    } else {
      for (const entry of home.entries || []) {
        append(summary, extensionCard(entry, 'homepage'));
      }
      const required = (home.required_on_join || []).map((item) => `${item.mod_id}@${item.version}（${item.side}）`);
      append(summary, infoLine('必装客户端包', required.length ? required.join('；') : '无'));
      const caps = Object.entries(home.required_capabilities || {}).map(([id, protocol]) => `${id}@协议${protocol}`);
      append(summary, infoLine('配套能力要求', caps.length ? caps.join('；') : '无'));
      const controls = Object.keys(home.controls || {});
      append(summary, infoLine('界面控件声明', controls.length ? `${controls.length} 个：${controls.join('、')}` : '无'));
    }
    byId('lobbyJson').textContent = JSON.stringify(state.overview.client_lobby, null, 2);
  }

  function infoLine(label, value) {
    const row = make('div', 'copy-row');
    append(row, make('span', '', `${label}：${value}`));
    return row;
  }

  function renderRequirements() {
    const join = state.overview.join_dependencies || {};
    const ready = Boolean(join.ok && join.ready);
    const joinChip = byId('joinReadyChip');
    joinChip.textContent = ready ? '依赖已满足' : '存在缺失或冲突';
    joinChip.className = `chip ${ready ? 'good' : 'bad'}`;
    const summary = byId('requirementSummary');
    clear(summary);
    const requiredPackages = (join.required_on_join || []).map((item) => {
      const capability = item.capability ? ` · 能力 ${item.capability}@${item.protocol_version}` : '';
      return `${item.mod_id}@${item.version}（${item.side}${capability}）`;
    });
    const requiredCaps = Object.entries(join.required_capabilities || {}).map(([id, protocol]) => `${id}@协议${protocol}`);
    const paired = (join.capabilities?.paired || []).map((item) => `${item.id}@协议${item.protocol_version}：客户端 ${(item.client || []).join(',')} ↔ 服务端 ${(item.server || []).join(',')}`);
    append(summary, infoLine('入服包', requiredPackages.length ? requiredPackages.join('；') : '无额外必装包'));
    append(summary, infoLine('客户端所需能力', requiredCaps.length ? requiredCaps.join('；') : '无'));
    append(summary, infoLine('已配对能力', paired.length ? paired.join('；') : '无'));
    append(summary, infoLine('直连房间', `允许本地包 ${join.direct_room?.allowed_local_mods?.length || 0} 个，阻止 ${join.direct_room?.blocked_mods?.length || 0} 个`));
    byId('joinJson').textContent = JSON.stringify(join, null, 2);
  }

  function safeLocalHref(value) {
    if (typeof value !== 'string') return null;
    const text = value.trim();
    if (!text) return null;
    if (text.startsWith('#') && !text.includes('\n') && !text.includes('\r')) return text;
    if (!text.startsWith('/') || text.startsWith('//')) return null;
    if (text.includes('\\') || text.includes('\n') || text.includes('\r') || text.includes('..')) return null;
    return text;
  }

  function extensionCard(entry, type) {
    const card = make('article', 'extension-card');
    const header = make('header');
    const title = entry.title || entry.label || entry.name || entry.id || '未命名入口';
    append(header, make('h4', '', title));
    const chips = make('div', 'chip-row');
    if (entry.kind || entry.type) append(chips, chip(entry.kind || entry.type));
    if (entry.effective !== undefined) {
      append(chips, chip(entry.effective ? '已生效' : '能力未满足', entry.effective ? 'good' : 'bad'));
    }
    if (entry.declarative) append(chips, chip('声明式'));
    append(header, chips);
    append(card, header);
    const description = entry.description || entry.subtitle || entry.summary || entry.text;
    if (description) append(card, make('p', '', description));
    const facts = make('dl', 'extension-fields');
    const addFact = (label, value) => {
      if (value === undefined || value === null || value === '') return;
      const row = make('div');
      append(row, make('dt', '', label), make('dd', '', formatValue(value)));
      append(facts, row);
    };
    addFact('入口标识', entry.id);
    addFact('所属模组', entry.mod_id ? `${entry.mod_id}@${entry.version || '?'}` : '');
    addFact('能力', entry.capability || entry.requires_capability);
    addFact('协议', entry.protocol_version);
    addFact('动作', entry.action || entry.event || entry.command || entry.function);
    addFact('界面字段', entry.fields || entry.config || entry.settings);
    if (facts.childElementCount) append(card, facts);
    const href = safeLocalHref(entry.href || entry.route || entry.link);
    if (href) {
      const link = make('a', 'button outlined', '打开同源声明入口');
      link.href = href;
      if (href.startsWith('/')) {
        link.target = '_blank';
        link.rel = 'noopener';
      }
      append(card, link);
    }
    if (type === 'homepage') {
      const preview = make('div', 'chip-row');
      append(preview, chip(entry.startup_mode ? `入口 ${entry.startup_mode}` : '自定义主页入口'));
      append(card, preview);
    }
    return card;
  }

  function renderServerUi() {
    const list = byId('serverUiList');
    clear(list);
    const ui = state.overview.server_ui || { enabled: false, entries: [] };
    const entries = Array.isArray(ui.entries) ? ui.entries : [];
    byId('serverUiChip').textContent = `${entries.length} 个`;
    if (!entries.length) {
      append(list, make('div', 'inline-empty', '没有已启用的服务端界面声明。启用带 server_ui / ui 入口的服务端包后会显示在这里。'));
      return;
    }
    for (const entry of entries) append(list, extensionCard(entry, 'server_ui'));
  }

  function renderServices() {
    const list = byId('servicesList');
    clear(list);
    const services = Array.isArray(state.overview.services) ? state.overview.services : [];
    const effective = services.filter((entry) => entry.effective !== false);
    byId('servicesChip').textContent = `${effective.length} 个生效`;
    if (!services.length) {
      append(list, make('div', 'inline-empty', '没有服务端功能声明。服务端包声明 function / service 入口并通过能力核对后，会在此登记为实际生效能力。'));
      return;
    }
    for (const entry of services) append(list, extensionCard(entry, 'service'));
  }

  function renderArtifacts() {
    const grid = byId('artifactSummary');
    clear(grid);
    const deployment = state.overview.deployment || {};
    const ready = Boolean(deployment.ready && deployment.generated);
    const deploymentChip = byId('deploymentChip');
    deploymentChip.textContent = ready ? '已生成并可入服' : '尚未生成有效交付';
    deploymentChip.className = `chip ${ready ? 'good' : 'bad'}`;
    const paths = deployment.paths || {};
    const labels = [
      ['directory', '服务器交付目录'],
      ['client_lobby', '客户端大厅/主页内容'],
      ['server_config', '服务端配置'],
      ['join_dependencies', '只读入服需求'],
    ];
    for (const [key, label] of labels) {
      const item = make('div', 'artifact-item');
      append(item, make('span', '', label), make('code', '', paths[key] || '尚未生成'));
      append(grid, item);
    }
  }

  function applyPermissions() {
    const writable = canWrite() && !state.busy;
    for (const node of document.querySelectorAll('[data-write="true"]')) {
      if (node.id === 'clearSelectionButton') {
        node.disabled = !writable || !(state.overview?.enabled || []).length;
      } else if (node.dataset.selectedLocked === 'true') {
        node.disabled = true;
      } else {
        node.disabled = !writable;
      }
    }
    byId('installPackageButton').disabled = !writable;
    byId('installDeploymentButton').disabled = !writable;
    byId('packageFile').disabled = !writable;
    byId('deploymentFile').disabled = !writable;
  }

  async function runMutation(task, successMessage, hintId) {
    if (state.busy) return;
    state.busy = true;
    applyPermissions();
    if (hintId) byId(hintId).textContent = '正在处理…';
    try {
      const overview = await task();
      state.overview = overview;
      render();
      if (hintId) byId(hintId).textContent = '已完成，交付产物已刷新。';
      toast(successMessage);
    } catch (error) {
      if (error.status !== 401) {
        if (hintId) byId(hintId).textContent = error.message;
        toast(error.message, true);
        renderAlerts(error.message);
      }
    } finally {
      state.busy = false;
      applyPermissions();
    }
  }

  async function readJsonFile(input, label) {
    const file = input.files?.[0];
    if (!file) throw new Error(`请选择${label}。`);
    const text = await file.text();
    try {
      return JSON.parse(text);
    } catch (error) {
      throw new Error(`${label}不是有效 JSON：${error.message}`);
    }
  }

  async function installPackage() {
    if (!canWrite()) return;
    let value;
    try {
      value = await readJsonFile(byId('packageFile'), '模组包文件');
    } catch (error) {
      toast(error.message, true);
      return;
    }
    await runMutation(
      () => api('/api/workbench-mods/install', { method: 'POST', body: { package: value } }),
      '模组包已安装到本服列表，尚未自动启用。',
      'packageUploadHint',
    );
    byId('packageFile').value = '';
  }

  async function installDeployment() {
    if (!canWrite()) return;
    let serverConfig;
    try {
      serverConfig = await readJsonFile(byId('deploymentFile'), '交付 server-config.json');
    } catch (error) {
      toast(error.message, true);
      return;
    }
    if (!window.confirm('安装工作台交付配置会替换本服当前启用列表并重新生成交付产物，是否继续？')) return;
    await runMutation(
      () => api('/api/workbench-mods/install-deployment', {
        method: 'POST',
        body: { server_config: serverConfig },
      }),
      '工作台交付配置已安装并启用。',
      'deploymentUploadHint',
    );
    byId('deploymentFile').value = '';
  }

  async function setPackageEnabled(modId, version, enabled) {
    const action = enabled ? 'enable' : 'disable';
    const path = `/api/workbench-mods/${encodeURIComponent(modId)}/${encodeURIComponent(version)}/${action}`;
    await runMutation(
      () => api(path, { method: 'POST' }),
      enabled ? '已启用并核对依赖与能力。' : '已停用该根包并重新解析依赖。',
    );
  }

  async function removePackage(modId, version) {
    if (!window.confirm(`确认删除已安装的 ${modId}@${version}？`)) return;
    const path = `/api/workbench-mods/${encodeURIComponent(modId)}/${encodeURIComponent(version)}`;
    await runMutation(
      () => api(path, { method: 'DELETE' }),
      '已删除未启用的模组包。',
    );
  }

  async function clearSelection() {
    if (!canWrite()) return;
    if (!window.confirm('停用全部本服模组并恢复默认入口与空入服需求？')) return;
    await runMutation(
      () => api('/api/workbench-mods/selection', { method: 'PUT', body: { enabled: [] } }),
      '已停用全部本服模组。',
    );
  }

  async function importAccessFile() {
    const input = byId('accessFile');
    try {
      const profile = await readJsonFile(input, '管理访问文件');
      if (profile.server_url && profile.server_url !== window.location.origin) {
        throw new Error('管理访问文件属于其他服务器地址，与当前页面不同源。');
      }
      const token = typeof profile.admin_token === 'string'
        ? profile.admin_token.trim()
        : typeof profile.token === 'string'
          ? profile.token.trim()
          : '';
      if (!token) throw new Error('管理访问文件缺少 admin_token。');
      const connected = await connect(token, false);
      if (connected) toast('已导入管理访问文件并连接。');
    } catch (error) {
      byId('authHint').textContent = error.message;
      toast(error.message, true);
    } finally {
      input.value = '';
    }
  }

  function bindEvents() {
    byId('authForm').addEventListener('submit', (event) => {
      event.preventDefault();
      connect(byId('tokenInput').value, false);
    });
    byId('accessFile').addEventListener('change', importAccessFile);
    byId('refreshButton').addEventListener('click', () => loadOverview());
    byId('signOutButton').addEventListener('click', signOut);
    byId('installPackageButton').addEventListener('click', installPackage);
    byId('installDeploymentButton').addEventListener('click', installDeployment);
    byId('clearSelectionButton').addEventListener('click', clearSelection);
  }

  async function boot() {
    bindEvents();
    const token = embeddedAccessKey() || sessionStorage.getItem(SESSION_KEY) || '';
    if (token) {
      const connected = await connect(token, true);
      if (connected) return;
    }
    showAuth();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', boot);
  } else {
    boot();
  }
})();
