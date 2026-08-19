//! Embedded single-page web UI for mobile and desktop "Magic Drop" file uploads.

use crate::auth::DropToken;

/// Render the complete self-contained HTML/CSS/JS upload dropzone.
pub fn render_drop_page(
    token: &DropToken,
    _total_quota_str: &str,
    remaining_quota_str: &str,
) -> String {
    let title = if token.label.is_empty() {
        "Magic Drop"
    } else {
        &token.label
    };
    let prefix = if token.prefix.is_empty() {
        "Root Directory"
    } else {
        &token.prefix
    };

    format!(
        r##"<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no">
  <title>{title} • LocalGarage Magic Drop</title>
  <style>
    :root {{
      --bg: #0d1117;
      --card-bg: rgba(22, 27, 34, 0.85);
      --border: #30363d;
      --accent: #58a6ff;
      --accent-glow: rgba(88, 166, 255, 0.25);
      --success: #3fb950;
      --text: #f0f6fc;
      --text-muted: #8b949e;
      --danger: #f85149;
    }}
    * {{ box-sizing: border-box; margin: 0; padding: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, Helvetica, Arial, sans-serif; }}
    body {{
      background-color: var(--bg);
      color: var(--text);
      min-height: 100vh;
      display: flex;
      flex-direction: column;
      align-items: center;
      padding: 20px 16px 40px;
    }}
    .container {{
      width: 100%;
      max-width: 540px;
      display: flex;
      flex-direction: column;
      gap: 20px;
    }}
    header {{
      text-align: center;
      padding: 10px 0;
    }}
    .badge {{
      display: inline-flex;
      align-items: center;
      gap: 6px;
      padding: 4px 12px;
      background: rgba(88, 166, 255, 0.12);
      border: 1px solid var(--accent);
      border-radius: 20px;
      color: var(--accent);
      font-size: 12px;
      font-weight: 600;
      letter-spacing: 0.5px;
      margin-bottom: 12px;
    }}
    h1 {{
      font-size: 26px;
      font-weight: 700;
      margin-bottom: 6px;
      color: #fff;
    }}
    .subtitle {{
      color: var(--text-muted);
      font-size: 14px;
    }}
    .card {{
      background: var(--card-bg);
      border: 1px solid var(--border);
      border-radius: 16px;
      padding: 20px;
      backdrop-filter: blur(12px);
      box-shadow: 0 8px 24px rgba(0,0,0,0.4);
    }}
    .meta-bar {{
      display: flex;
      justify-content: space-between;
      align-items: center;
      font-size: 12px;
      color: var(--text-muted);
      border-bottom: 1px solid var(--border);
      padding-bottom: 12px;
      margin-bottom: 16px;
    }}
    .drop-zone {{
      border: 2px dashed var(--border);
      border-radius: 12px;
      padding: 36px 20px;
      text-align: center;
      background: rgba(13, 17, 23, 0.4);
      cursor: pointer;
      transition: all 0.2s ease;
      position: relative;
    }}
    .drop-zone.dragover {{
      border-color: var(--accent);
      background: var(--accent-glow);
    }}
    .drop-icon {{
      font-size: 40px;
      margin-bottom: 12px;
      display: block;
    }}
    .choose-btn {{
      display: inline-block;
      background: var(--accent);
      color: #0d1117;
      font-weight: 600;
      padding: 12px 24px;
      border-radius: 10px;
      margin-top: 12px;
      font-size: 15px;
      box-shadow: 0 4px 12px var(--accent-glow);
    }}
    input[type="file"] {{
      position: absolute;
      top: 0; left: 0; width: 100%; height: 100%;
      opacity: 0;
      cursor: pointer;
    }}
    .file-list {{
      display: flex;
      flex-direction: column;
      gap: 10px;
      max-height: 280px;
      overflow-y: auto;
      margin-top: 16px;
    }}
    .file-item {{
      display: flex;
      align-items: center;
      justify-content: space-between;
      background: rgba(13, 17, 23, 0.6);
      padding: 10px 14px;
      border-radius: 8px;
      border: 1px solid var(--border);
      font-size: 13px;
    }}
    .file-info {{
      display: flex;
      align-items: center;
      gap: 10px;
      overflow: hidden;
    }}
    .file-thumb {{
      width: 36px;
      height: 36px;
      border-radius: 6px;
      object-fit: cover;
      background: var(--border);
      display: flex;
      align-items: center;
      justify-content: center;
      font-size: 16px;
      flex-shrink: 0;
    }}
    .file-name {{
      white-space: nowrap;
      overflow: hidden;
      text-overflow: ellipsis;
      max-width: 220px;
      font-weight: 500;
    }}
    .file-size {{
      color: var(--text-muted);
      font-size: 11px;
    }}
    .upload-btn {{
      width: 100%;
      background: var(--success);
      color: #fff;
      border: none;
      font-size: 16px;
      font-weight: 600;
      padding: 14px;
      border-radius: 10px;
      cursor: pointer;
      transition: opacity 0.2s;
      margin-top: 16px;
      display: none;
    }}
    .upload-btn:active {{
      opacity: 0.85;
    }}
    .progress-bar-container {{
      width: 100%;
      height: 8px;
      background: var(--border);
      border-radius: 4px;
      overflow: hidden;
      margin-top: 14px;
      display: none;
    }}
    .progress-bar {{
      height: 100%;
      width: 0%;
      background: var(--success);
      transition: width 0.15s ease;
    }}
    .status-msg {{
      margin-top: 12px;
      text-align: center;
      font-size: 13px;
      color: var(--text-muted);
    }}
    .success-panel {{
      display: none;
      text-align: center;
      padding: 30px 10px;
    }}
    .success-icon {{
      font-size: 54px;
      margin-bottom: 14px;
      display: block;
    }}
    footer {{
      margin-top: auto;
      text-align: center;
      font-size: 12px;
      color: var(--text-muted);
    }}
  </style>
</head>
<body>
  <div class="container">
    <header>
      <div class="badge">⚡ DIRECT LOCALGARAGE DROP</div>
      <h1>{title}</h1>
      <p class="subtitle">Drop photos, videos, or documents directly to host vault</p>
    </header>

    <div class="card" id="main-card">
      <div class="meta-bar">
        <span>📁 <b>Target:</b> {prefix}</span>
        <span>📊 <b>Quota:</b> {remaining_quota_str} left</span>
      </div>

      <div id="upload-flow">
        <div class="drop-zone" id="drop-zone">
          <span class="drop-icon">📷</span>
          <h3>Drag & drop photos or files</h3>
          <p style="font-size: 12px; color: var(--text-muted); margin-top: 4px;">Tap below to pick from photo gallery or camera</p>
          <div class="choose-btn">Choose Files</div>
          <input type="file" id="file-input" multiple accept="image/*,video/*,audio/*,*/*">
        </div>

        <div class="file-list" id="file-list"></div>

        <div class="progress-bar-container" id="progress-container">
          <div class="progress-bar" id="progress-bar"></div>
        </div>
        <div class="status-msg" id="status-msg"></div>

        <button class="upload-btn" id="upload-btn">Send Files to Vault</button>
      </div>

      <div class="success-panel" id="success-panel">
        <span class="success-icon">🎉</span>
        <h2 style="margin-bottom: 8px;">Uploads Complete!</h2>
        <p style="color: var(--text-muted); font-size: 14px; margin-bottom: 20px;" id="success-summary">Your files were received and stored safely.</p>
        <button class="choose-btn" style="border:none; cursor:pointer;" onclick="location.reload()">Drop More Files</button>
      </div>
    </div>

    <footer>
      🔒 End-to-end authenticated • Direct peer connection
    </footer>
  </div>

  <script>
    const fileInput = document.getElementById('file-input');
    const dropZone = document.getElementById('drop-zone');
    const fileList = document.getElementById('file-list');
    const uploadBtn = document.getElementById('upload-btn');
    const progressContainer = document.getElementById('progress-container');
    const progressBar = document.getElementById('progress-bar');
    const statusMsg = document.getElementById('status-msg');
    const successPanel = document.getElementById('success-panel');
    const uploadFlow = document.getElementById('upload-flow');
    const successSummary = document.getElementById('success-summary');

    let selectedFiles = [];

    fileInput.addEventListener('change', (e) => {{
      handleFiles(Array.from(e.target.files));
    }});

    dropZone.addEventListener('dragover', (e) => {{
      e.preventDefault();
      dropZone.classList.add('dragover');
    }});

    dropZone.addEventListener('dragleave', () => {{
      dropZone.classList.remove('dragover');
    }});

    dropZone.addEventListener('drop', (e) => {{
      e.preventDefault();
      dropZone.classList.remove('dragover');
      if (e.dataTransfer.files.length > 0) {{
        handleFiles(Array.from(e.dataTransfer.files));
      }}
    }});

    function formatBytes(bytes) {{
      if (bytes === 0) return '0 B';
      const k = 1024;
      const sizes = ['B', 'KB', 'MB', 'GB'];
      const i = Math.floor(Math.log(bytes) / Math.log(k));
      return parseFloat((bytes / Math.pow(k, i)).toFixed(1)) + ' ' + sizes[i];
    }}

    function handleFiles(files) {{
      selectedFiles = selectedFiles.concat(files);
      renderList();
    }}

    function renderList() {{
      fileList.innerHTML = '';
      if (selectedFiles.length === 0) {{
        uploadBtn.style.display = 'none';
        return;
      }}

      selectedFiles.forEach((file, index) => {{
        const item = document.createElement('div');
        item.className = 'file-item';

        const isImg = file.type.startsWith('image/');
        const icon = isImg ? '🖼️' : file.type.startsWith('video/') ? '🎥' : '📄';

        item.innerHTML = `
          <div class="file-info">
            <div class="file-thumb">${{icon}}</div>
            <div>
              <div class="file-name">${{file.name}}</div>
              <div class="file-size">${{formatBytes(file.size)}}</div>
            </div>
          </div>
          <button style="background:none; border:none; color:var(--danger); cursor:pointer; font-size:16px;" onclick="removeFile(${{index}})">✕</button>
        `;
        fileList.appendChild(item);
      }});

      uploadBtn.style.display = 'block';
      uploadBtn.textContent = `Send ${{selectedFiles.length}} File${{selectedFiles.length > 1 ? 's' : ''}} (${{formatBytes(selectedFiles.reduce((acc, f) => acc + f.size, 0))}})`;
    }}

    window.removeFile = function(idx) {{
      selectedFiles.splice(idx, 1);
      renderList();
    }};

    uploadBtn.addEventListener('click', async () => {{
      if (selectedFiles.length === 0) return;

      uploadBtn.disabled = true;
      uploadBtn.style.opacity = '0.5';
      progressContainer.style.display = 'block';
      
      const totalBytes = selectedFiles.reduce((acc, f) => acc + f.size, 0);
      let uploadedBytes = 0;
      let succeededCount = 0;

      for (let i = 0; i < selectedFiles.length; i++) {{
        const file = selectedFiles[i];
        statusMsg.textContent = `Uploading [${{i + 1}}/${{selectedFiles.length}}] ${{file.name}}...`;

        try {{
          const url = `/drop/{token_id}/upload?name=${{encodeURIComponent(file.name)}}`;
          const resp = await fetch(url, {{
            method: 'POST',
            body: file,
            headers: {{
              'Content-Type': file.type || 'application/octet-stream'
            }}
          }});

          if (!resp.ok) {{
            const err = await resp.text();
            throw new Error(err || 'Upload rejected');
          }}

          uploadedBytes += file.size;
          succeededCount++;
          const percent = Math.min(100, Math.round((uploadedBytes / totalBytes) * 100));
          progressBar.style.width = percent + '%';
        }} catch (err) {{
          statusMsg.textContent = `Error on ${{file.name}}: ${{err.message}}`;
          statusMsg.style.color = 'var(--danger)';
          uploadBtn.disabled = false;
          uploadBtn.style.opacity = '1';
          return;
        }}
      }}

      uploadFlow.style.display = 'none';
      successPanel.style.display = 'block';
      successSummary.textContent = `Successfully stored ${{succeededCount}} file(s) (${{formatBytes(uploadedBytes)}}) in '${{prefix}}'.`;
    }});
  </script>
</body>
</html>
"##,
        title = title,
        prefix = prefix,
        token_id = token.id,
        remaining_quota_str = remaining_quota_str,
    )
}
