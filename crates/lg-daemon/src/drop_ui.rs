//! Embedded single-page web UI for mobile and desktop "Magic Drop" file uploads.

use crate::auth::DropToken;

/// Render the complete self-contained HTML/CSS/JS upload dropzone.
pub fn render_drop_page(
    token: &DropToken,
    _total_quota_str: &str,
    remaining_quota_str: &str,
) -> String {
    // The label and prefix are an administrator's free text, shown on a page
    // served from the daemon's own origin: escape them as HTML text.
    let title = escape_html(if token.label.is_empty() {
        "Magic Drop"
    } else {
        &token.label
    });
    let prefix = escape_html(if token.prefix.is_empty() {
        "Root Directory"
    } else {
        &token.prefix
    });

    let token_id = &token.id;

    format!(
        r##"<!DOCTYPE html>
<html lang="en" class="dark">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no">
  <title>{title} • LocalGarage Magic Drop</title>
  <link rel="preconnect" href="https://fonts.googleapis.com">
  <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
  <link href="https://fonts.googleapis.com/css2?family=Inter:wght@400;500;600;700&family=JetBrains+Mono:wght@400;500;600&display=swap" rel="stylesheet">
  <style>
    :root {{
      --bg: #09090b;
      --card: #121215;
      --border: rgba(255, 255, 255, 0.08);
      --accent: #38bdf8;
      --accent-glow: rgba(56, 189, 248, 0.15);
      --success: #4ade80;
      --success-glow: rgba(74, 222, 128, 0.15);
      --danger: #f87171;
      --text: #fafafa;
      --text-muted: #a1a1aa;
      --text-dim: #71717a;
      --radius-sm: 8px;
      --radius-md: 12px;
      --radius-lg: 16px;
      --radius-full: 9999px;
    }}
    * {{ box-sizing: border-box; margin: 0; padding: 0; font-family: 'Inter', -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; }}
    body {{
      background-color: var(--bg);
      background-image: 
        radial-gradient(circle at 50% 0%, rgba(56, 189, 248, 0.08) 0%, transparent 60%),
        radial-gradient(circle at 100% 100%, rgba(139, 92, 246, 0.04) 0%, transparent 40%);
      color: var(--text);
      min-height: 100vh;
      display: flex;
      flex-direction: column;
      align-items: center;
      padding: 24px 16px 60px;
      -webkit-font-smoothing: antialiased;
    }}
    .container {{
      width: 100%;
      max-width: 600px;
      display: flex;
      flex-direction: column;
      gap: 16px;
    }}
    header {{
      text-align: center;
      padding: 8px 0 16px;
      display: flex;
      flex-direction: column;
      align-items: center;
      gap: 8px;
    }}
    .badge {{
      display: inline-flex;
      align-items: center;
      gap: 6px;
      padding: 4px 12px;
      background: var(--accent-glow);
      border: 1px solid rgba(56, 189, 248, 0.3);
      border-radius: var(--radius-full);
      color: var(--accent);
      font-size: 11px;
      font-weight: 600;
      letter-spacing: 0.5px;
      text-transform: uppercase;
    }}
    .badge-dot {{
      width: 6px;
      height: 6px;
      background: var(--accent);
      border-radius: 50%;
      box-shadow: 0 0 8px var(--accent);
      animation: pulse 2s infinite;
    }}
    @keyframes pulse {{
      0%, 100% {{ opacity: 1; transform: scale(1); }}
      50% {{ opacity: 0.4; transform: scale(0.85); }}
    }}
    h1 {{
      font-size: 26px;
      font-weight: 700;
      color: #fff;
      letter-spacing: -0.5px;
    }}
    .subtitle {{
      color: var(--text-muted);
      font-size: 13px;
    }}
    .card {{
      background: var(--card);
      border: 1px solid var(--border);
      border-radius: var(--radius-lg);
      padding: 20px;
      box-shadow: 0 12px 32px -8px rgba(0, 0, 0, 0.5);
      transition: all 0.2s ease;
    }}
    .meta-bar {{
      display: flex;
      justify-content: space-between;
      align-items: center;
      font-size: 12px;
      color: var(--text-muted);
      padding-bottom: 14px;
      margin-bottom: 16px;
      border-bottom: 1px solid var(--border);
    }}
    .meta-item {{
      display: flex;
      align-items: center;
      gap: 6px;
    }}
    .meta-val {{
      color: var(--text);
      font-weight: 600;
      font-family: 'JetBrains Mono', monospace;
    }}
    .dropzone {{
      border: 2px dashed rgba(255, 255, 255, 0.15);
      border-radius: var(--radius-md);
      padding: 36px 20px;
      text-align: center;
      cursor: pointer;
      background: rgba(255, 255, 255, 0.015);
      transition: all 0.2s cubic-bezier(0.4, 0, 0.2, 1);
      display: flex;
      flex-direction: column;
      align-items: center;
      gap: 12px;
      position: relative;
    }}
    .dropzone:hover, .dropzone.dragover {{
      border-color: var(--accent);
      background: var(--accent-glow);
      box-shadow: 0 0 24px rgba(56, 189, 248, 0.12);
      transform: scale(1.005);
    }}
    .dropzone-icon {{
      width: 52px;
      height: 52px;
      border-radius: 50%;
      background: rgba(56, 189, 248, 0.1);
      border: 1px solid rgba(56, 189, 248, 0.2);
      display: flex;
      align-items: center;
      justify-content: center;
      color: var(--accent);
      margin-bottom: 4px;
    }}
    .dropzone-title {{
      font-size: 16px;
      font-weight: 600;
      color: #fff;
    }}
    .dropzone-sub {{
      font-size: 12px;
      color: var(--text-muted);
      max-width: 320px;
      line-height: 1.4;
    }}
    .dropzone-actions {{
      display: flex;
      gap: 8px;
      margin-top: 6px;
    }}
    .btn-action {{
      display: inline-flex;
      align-items: center;
      gap: 6px;
      padding: 7px 14px;
      border-radius: var(--radius-sm);
      font-size: 12px;
      font-weight: 500;
      background: rgba(255, 255, 255, 0.05);
      border: 1px solid var(--border);
      color: var(--text);
      cursor: pointer;
      transition: all 0.15s ease;
    }}
    .btn-action:hover {{
      background: rgba(255, 255, 255, 0.1);
      border-color: rgba(255, 255, 255, 0.2);
    }}
    .queue-section {{
      display: none;
      flex-direction: column;
      gap: 12px;
      margin-top: 16px;
    }}
    .queue-header {{
      display: flex;
      justify-content: space-between;
      align-items: center;
      font-size: 13px;
      font-weight: 600;
      color: var(--text-muted);
    }}
    .queue-list {{
      display: flex;
      flex-direction: column;
      gap: 8px;
      max-height: 280px;
      overflow-y: auto;
      padding-right: 4px;
    }}
    .file-item {{
      display: flex;
      align-items: center;
      justify-content: space-between;
      padding: 10px 14px;
      background: rgba(255, 255, 255, 0.03);
      border: 1px solid var(--border);
      border-radius: var(--radius-md);
      font-size: 13px;
      transition: all 0.15s ease;
    }}
    .file-item:hover {{
      background: rgba(255, 255, 255, 0.05);
      border-color: rgba(255, 255, 255, 0.12);
    }}
    .file-info {{
      display: flex;
      align-items: center;
      gap: 10px;
      min-width: 0;
      flex: 1;
    }}
    .file-icon {{
      width: 32px;
      height: 32px;
      border-radius: var(--radius-sm);
      background: rgba(56, 189, 248, 0.1);
      border: 1px solid rgba(56, 189, 248, 0.2);
      color: var(--accent);
      display: flex;
      align-items: center;
      justify-content: center;
      font-size: 10px;
      font-weight: 700;
      font-family: 'JetBrains Mono', monospace;
      flex-shrink: 0;
    }}
    .file-details {{
      display: flex;
      flex-direction: column;
      min-width: 0;
    }}
    .file-name {{
      font-weight: 500;
      color: #fff;
      white-space: nowrap;
      overflow: hidden;
      text-overflow: ellipsis;
    }}
    .file-size {{
      font-size: 11px;
      color: var(--text-dim);
      font-family: 'JetBrains Mono', monospace;
    }}
    .file-status {{
      display: flex;
      align-items: center;
      gap: 8px;
      font-size: 12px;
      font-weight: 500;
    }}
    .status-badge {{
      padding: 2px 8px;
      border-radius: var(--radius-full);
      font-size: 11px;
      font-weight: 600;
    }}
    .status-queued {{ background: rgba(255, 255, 255, 0.06); color: var(--text-muted); }}
    .status-uploading {{ background: var(--accent-glow); color: var(--accent); }}
    .status-done {{ background: var(--success-glow); color: var(--success); }}
    .status-error {{ background: rgba(248, 113, 113, 0.15); color: var(--danger); }}
    .loader-dashboard {{
      display: none;
      flex-direction: column;
      gap: 14px;
      padding: 16px;
      background: rgba(56, 189, 248, 0.03);
      border: 1px solid rgba(56, 189, 248, 0.2);
      border-radius: var(--radius-md);
      margin-top: 16px;
    }}
    .loader-top {{
      display: flex;
      justify-content: space-between;
      align-items: flex-end;
    }}
    .loader-title {{
      font-size: 14px;
      font-weight: 600;
      color: #fff;
      display: flex;
      align-items: center;
      gap: 8px;
    }}
    .loader-sent {{
      font-size: 13px;
      font-family: 'JetBrains Mono', monospace;
      color: var(--accent);
      font-weight: 600;
    }}
    .progress-track {{
      width: 100%;
      height: 10px;
      background: rgba(255, 255, 255, 0.08);
      border-radius: var(--radius-full);
      overflow: hidden;
      position: relative;
    }}
    .progress-fill {{
      height: 100%;
      width: 0%;
      background: linear-gradient(90deg, #38bdf8, #818cf8, #4ade80);
      border-radius: var(--radius-full);
      transition: width 0.15s ease-out;
      box-shadow: 0 0 12px rgba(56, 189, 248, 0.5);
    }}
    .loader-stats {{
      display: flex;
      justify-content: space-between;
      font-size: 12px;
      color: var(--text-muted);
      font-family: 'JetBrains Mono', monospace;
    }}
    .btn-submit {{
      width: 100%;
      padding: 14px 20px;
      background: #fff;
      color: #000;
      border: none;
      border-radius: var(--radius-md);
      font-size: 14px;
      font-weight: 600;
      cursor: pointer;
      display: flex;
      align-items: center;
      justify-content: center;
      gap: 8px;
      transition: all 0.2s cubic-bezier(0.4, 0, 0.2, 1);
      margin-top: 16px;
      box-shadow: 0 4px 16px rgba(255, 255, 255, 0.15);
    }}
    .btn-submit:hover:not(:disabled) {{
      background: #e4e4e7;
      transform: translateY(-1px);
      box-shadow: 0 6px 20px rgba(255, 255, 255, 0.25);
    }}
    .btn-submit:disabled {{
      opacity: 0.5;
      cursor: not-allowed;
      box-shadow: none;
    }}
    footer {{
      display: flex;
      align-items: center;
      justify-content: center;
      gap: 8px;
      font-size: 11px;
      color: var(--text-dim);
      margin-top: 8px;
    }}
    .shield-icon {{
      color: var(--success);
    }}
    .summary-card {{
      display: none;
      text-align: center;
      padding: 32px 20px;
      flex-direction: column;
      align-items: center;
      gap: 16px;
    }}
    .success-ring {{
      width: 64px;
      height: 64px;
      border-radius: 50%;
      background: var(--success-glow);
      border: 1px solid var(--success);
      color: var(--success);
      display: flex;
      align-items: center;
      justify-content: center;
      font-size: 28px;
      box-shadow: 0 0 32px rgba(74, 222, 128, 0.25);
    }}
  </style>
</head>
<body>
  <div class="container">
    <header>
      <div class="badge">
        <span class="badge-dot"></span>
        LocalGarage Secure Drop
      </div>
      <h1>{title}</h1>
      <p class="subtitle">Directly streams encrypted chunks into vault: <strong>{prefix}</strong></p>
    </header>

    <div class="card" id="uploadCard">
      <div class="meta-bar">
        <div class="meta-item">
          <span>Destination:</span>
          <span class="meta-val">{prefix}</span>
        </div>
        <div class="meta-item">
          <span>Quota Available:</span>
          <span class="meta-val">{remaining_quota_str}</span>
        </div>
      </div>

      <!-- Drop Area -->
      <div class="dropzone" id="dropzone">
        <div class="dropzone-icon">
          <svg width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"></path>
            <polyline points="17 8 12 3 7 8"></polyline>
            <line x1="12" y1="3" x2="12" y2="15"></line>
          </svg>
        </div>
        <div class="dropzone-title">Drop photos, videos, or files here</div>
        <div class="dropzone-sub">Supports 4K video, gallery batch selection, and documents. Multi-file upload supported.</div>
        <div class="dropzone-actions">
          <button type="button" class="btn-action" id="browseBtn">
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
              <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z"></path>
              <polyline points="14 2 14 8 20 8"></polyline>
            </svg>
            Choose Files
          </button>
        </div>
        <input type="file" id="fileInput" multiple accept="image/*,video/*,audio/*,*/*" style="display: none;">
      </div>

      <!-- File Queue List -->
      <div class="queue-section" id="queueSection">
        <div class="queue-header">
          <span id="queueCount">0 files selected</span>
          <button type="button" class="btn-action" id="clearBtn" style="padding: 4px 8px; font-size: 11px;">Clear</button>
        </div>
        <div class="queue-list" id="queueList"></div>
      </div>

      <!-- Live Data Sent Loader Dashboard -->
      <div class="loader-dashboard" id="loaderDashboard">
        <div class="loader-top">
          <div class="loader-title">
            <svg class="spinner" width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
              <circle cx="12" cy="12" r="10" stroke="currentColor" stroke-opacity="0.25"></circle>
              <path d="M12 2a10 10 0 0 1 10 10" stroke="#38bdf8"></path>
            </svg>
            <span id="loaderStatus">Streaming chunks to vault...</span>
          </div>
          <div class="loader-sent" id="loaderSent">0 B / 0 B (0%)</div>
        </div>
        <div class="progress-track">
          <div class="progress-fill" id="progressFill"></div>
        </div>
        <div class="loader-stats">
          <span id="loaderSpeed">Speed: 0.0 MB/s</span>
          <span id="loaderEta">ETA: --</span>
        </div>
      </div>

      <!-- Upload Button -->
      <button type="button" class="btn-submit" id="submitBtn" disabled>
        <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
          <path d="M4 14.899A7 7 0 1 1 15.71 8h1.79a4.5 4.5 0 0 1 2.5 8.242"></path>
          <path d="M12 12v9"></path>
          <path d="m16 16-4-4-4 4"></path>
        </svg>
        Send Files to Vault
      </button>
    </div>

    <!-- Success Summary Card -->
    <div class="card summary-card" id="summaryCard">
      <div class="success-ring">✓</div>
      <h2 style="font-size: 20px; font-weight: 700;">Vault Deposit Successful!</h2>
      <p class="subtitle" id="summaryDetails" style="max-width: 360px; line-height: 1.5;"></p>
      <button type="button" class="btn-submit" id="uploadMoreBtn" style="margin-top: 8px;">
        Upload More Files
      </button>
    </div>

    <footer>
      <svg class="shield-icon" width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2">
        <path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"></path>
      </svg>
      <span>Zero-Knowledge ChaCha20-Poly1305 AEAD • BLAKE3 Self-Verifying Chunks</span>
    </footer>
  </div>

  <script>
    const tokenId = '{token_id}';
    let selectedFiles = [];
    let isUploading = false;

    const dropzone = document.getElementById('dropzone');
    const fileInput = document.getElementById('fileInput');
    const browseBtn = document.getElementById('browseBtn');
    const queueSection = document.getElementById('queueSection');
    const queueCount = document.getElementById('queueCount');
    const queueList = document.getElementById('queueList');
    const clearBtn = document.getElementById('clearBtn');
    const submitBtn = document.getElementById('submitBtn');
    const loaderDashboard = document.getElementById('loaderDashboard');
    const loaderStatus = document.getElementById('loaderStatus');
    const loaderSent = document.getElementById('loaderSent');
    const progressFill = document.getElementById('progressFill');
    const loaderSpeed = document.getElementById('loaderSpeed');
    const loaderEta = document.getElementById('loaderEta');
    const uploadCard = document.getElementById('uploadCard');
    const summaryCard = document.getElementById('summaryCard');
    const summaryDetails = document.getElementById('summaryDetails');
    const uploadMoreBtn = document.getElementById('uploadMoreBtn');

    // Drag & Drop
    ['dragenter', 'dragover'].forEach(name => {{
      dropzone.addEventListener(name, (e) => {{ e.preventDefault(); dropzone.classList.add('dragover'); }});
    }});
    ['dragleave', 'drop'].forEach(name => {{
      dropzone.addEventListener(name, (e) => {{ e.preventDefault(); dropzone.classList.remove('dragover'); }});
    }});
    dropzone.addEventListener('drop', (e) => {{
      if (e.dataTransfer.files.length) handleFiles(e.dataTransfer.files);
    }});
    browseBtn.addEventListener('click', (e) => {{ e.stopPropagation(); fileInput.click(); }});
    dropzone.addEventListener('click', () => fileInput.click());
    fileInput.addEventListener('change', () => {{
      if (fileInput.files.length) handleFiles(fileInput.files);
    }});
    clearBtn.addEventListener('click', () => resetQueue());

    function handleFiles(fileList) {{
      for (const file of fileList) {{
        if (!selectedFiles.some(f => f.name === file.name && f.size === file.size)) {{
          selectedFiles.push(file);
        }}
      }}
      renderQueue();
    }}

    function resetQueue() {{
      selectedFiles = [];
      fileInput.value = '';
      renderQueue();
    }}

    function formatBytes(bytes) {{
      if (bytes === 0) return '0 B';
      const k = 1024;
      const sizes = ['B', 'KB', 'MB', 'GB', 'TB'];
      const i = Math.floor(Math.log(bytes) / Math.log(k));
      return parseFloat((bytes / Math.pow(k, i)).toFixed(2)) + ' ' + sizes[i];
    }}

    function getExt(name) {{
      const p = name.lastIndexOf('.');
      return p !== -1 ? name.substring(p + 1).toUpperCase().slice(0, 4) : 'FILE';
    }}

    // File names come from the uploader's disk; never parse them as HTML.
    function escapeHtml(text) {{
      return String(text).replace(/[&<>"']/g, (c) => ({{
        '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;'
      }})[c]);
    }}

    function renderQueue() {{
      queueList.innerHTML = '';
      if (selectedFiles.length === 0) {{
        queueSection.style.display = 'none';
        submitBtn.disabled = true;
        submitBtn.innerText = 'Send Files to Vault';
        return;
      }}

      queueSection.style.display = 'flex';
      submitBtn.disabled = false;
      const totalBytes = selectedFiles.reduce((acc, f) => acc + f.size, 0);
      queueCount.innerText = `${{selectedFiles.length}} file(s) selected (${{formatBytes(totalBytes)}})`;
      submitBtn.innerHTML = `Send ${{selectedFiles.length}} File(s) (${{formatBytes(totalBytes)}}) to Vault`;

      selectedFiles.forEach((file, idx) => {{
        const item = document.createElement('div');
        item.className = 'file-item';
        item.id = `file-item-${{idx}}`;
        item.innerHTML = `
          <div class="file-info">
            <div class="file-icon">${{escapeHtml(getExt(file.name))}}</div>
            <div class="file-details">
              <span class="file-name">${{escapeHtml(file.name)}}</span>
              <span class="file-size">${{formatBytes(file.size)}}</span>
            </div>
          </div>
          <div class="file-status">
            <span class="status-badge status-queued" id="status-${{idx}}">Queued</span>
          </div>
        `;
        queueList.appendChild(item);
      }});
    }}

    submitBtn.addEventListener('click', async () => {{
      if (isUploading || selectedFiles.length === 0) return;
      isUploading = true;
      submitBtn.disabled = true;
      clearBtn.disabled = true;
      browseBtn.disabled = true;
      loaderDashboard.style.display = 'flex';

      const totalFiles = selectedFiles.length;
      const totalBytes = selectedFiles.reduce((acc, f) => acc + f.size, 0);
      let bytesUploadedBeforeCurrent = 0;
      let startTime = Date.now();
      let lastLoaded = 0;
      let lastTime = startTime;

      for (let i = 0; i < totalFiles; i++) {{
        const file = selectedFiles[i];
        const statusBadge = document.getElementById(`status-${{i}}`);
        if (statusBadge) {{
          statusBadge.className = 'status-badge status-uploading';
          statusBadge.innerText = 'Streaming...';
        }}
        loaderStatus.innerText = `Uploading file ${{i + 1}} of ${{totalFiles}}: ${{file.name}}`;

        await uploadSingleFile(file, (loaded) => {{
          const totalLoaded = bytesUploadedBeforeCurrent + loaded;
          const pct = Math.min(100, Math.round((totalLoaded / totalBytes) * 100));
          progressFill.style.width = `${{pct}}%`;
          loaderSent.innerText = `${{formatBytes(totalLoaded)}} / ${{formatBytes(totalBytes)}} (${{pct}}%)`;

          // Calculate Speed & ETA
          const now = Date.now();
          const timeDiff = (now - lastTime) / 1000;
          if (timeDiff >= 0.3) {{
            const bytesDiff = totalLoaded - lastLoaded;
            const speedBps = bytesDiff / timeDiff;
            loaderSpeed.innerText = `Speed: ${{formatBytes(speedBps)}}/s`;
            const remainingBytes = totalBytes - totalLoaded;
            const etaSecs = speedBps > 0 ? Math.ceil(remainingBytes / speedBps) : 0;
            loaderEta.innerText = etaSecs > 0 ? `ETA: ~${{etaSecs}}s` : 'ETA: finalizing...';
            lastLoaded = totalLoaded;
            lastTime = now;
          }}
        }});

        bytesUploadedBeforeCurrent += file.size;
        if (statusBadge) {{
          statusBadge.className = 'status-badge status-done';
          statusBadge.innerText = '✓ Encrypted';
        }}
      }}

      // Completed Summary
      const elapsed = Math.max(1, Math.round((Date.now() - startTime) / 1000));
      const avgSpeed = formatBytes(totalBytes / elapsed);
      uploadCard.style.display = 'none';
      summaryCard.style.display = 'flex';
      summaryDetails.innerHTML = `Deposited <strong>${{totalFiles}} file(s)</strong> totaling <strong>${{formatBytes(totalBytes)}}</strong> into your encrypted vault.<br><span style="color: var(--text-muted); font-size: 12px; margin-top: 4px; display: inline-block;">Average speed: ${{avgSpeed}}/s in ${{elapsed}}s</span>`;
    }});

    function uploadSingleFile(file, onProgress) {{
      return new Promise((resolve, reject) => {{
        const xhr = new XMLHttpRequest();
        const url = `/drop/${{tokenId}}/upload`;
        xhr.open('POST', url, true);
        xhr.setRequestHeader('X-LG-File-Name', encodeURIComponent(file.name));
        xhr.setRequestHeader('Content-Type', file.type || 'application/octet-stream');

        xhr.upload.onprogress = (e) => {{
          if (e.lengthComputable) {{
            onProgress(e.loaded);
          }}
        }};

        xhr.onload = () => {{
          if (xhr.status >= 200 && xhr.status < 300) {{
            resolve();
          }} else {{
            reject(new Error(`Upload failed with status ${{xhr.status}}`));
          }}
        }};

        xhr.onerror = () => reject(new Error('Network error during upload'));
        xhr.send(file);
      }});
    }}

    uploadMoreBtn.addEventListener('click', () => {{
      resetQueue();
      isUploading = false;
      loaderDashboard.style.display = 'none';
      progressFill.style.width = '0%';
      summaryCard.style.display = 'none';
      uploadCard.style.display = 'block';
    }});
  </script>
</body>
</html>
"##,
        title = title,
        prefix = prefix,
        token_id = token_id,
        remaining_quota_str = remaining_quota_str,
    )
}

/// Escape text for an HTML text or attribute context.
fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}
