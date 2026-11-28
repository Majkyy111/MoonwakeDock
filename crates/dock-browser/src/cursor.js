(at) => {
  let cursor = document.getElementById('__dock_cursor');
  if (!cursor) {
    cursor = document.createElement('div');
    cursor.id = '__dock_cursor';
    cursor.style.cssText = 'position:fixed;z-index:2147483647;width:14px;height:14px;margin:-7px 0 0 -7px;border-radius:50%;background:rgba(150,120,255,.55);border:2px solid #fff;box-shadow:0 0 0 1px rgba(0,0,0,.55);pointer-events:none;transition:left .12s,top .12s';
    document.documentElement.appendChild(cursor);
  }
  cursor.style.left = at.x + 'px';
  cursor.style.top = at.y + 'px';
}
