(() => {
  'use strict';
  const rootSel = '[data-codex-composer-root][data-composer-placement="thread"]';
  const replaceEvent = 'codexpro-usage-replace';
  // A disconnected renderer session can leave its closed shadow root behind.
  globalThis.codexPro?.stop();
  document.dispatchEvent(new Event(replaceEvent));
  document.querySelectorAll(rootSel+' > [data-codexpro="usage"]').forEach(node=>node.remove());
  const attr = 'data-above-composer-conversation-id';
  const visible = node => !!node && node.isConnected && node.getClientRects().length &&
    !node.closest('[inert],[aria-hidden="true"]') && getComputedStyle(node).visibility !== 'hidden';
  const normalize = value => {
    const id = (value || '').replace(/^local:/, '').toLowerCase();
    return /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/.test(id) ? id : '';
  };
  let root, id = '', revision = 0, fingerprint = '', scheduled = false, stopped = false;
  const host = document.createElement('div');
  host.dataset.codexpro = 'usage';
  host.style.cssText = 'display:block;flex:none;min-width:0;width:100%;height:24px;align-self:stretch;box-sizing:border-box;overflow:hidden;pointer-events:auto';
  const shadow = host.attachShadow({mode:'closed'});
  const element = (parent,name,cls) => {
    const el = document.createElement(name);
    el.className = cls; parent.append(el); return el;
  };
  element(shadow,'style','').textContent = [
    ':host{container-type:inline-size}',
    '.row{box-sizing:border-box;display:flex;align-items:center;justify-content:center;gap:18px;height:24px;padding-top:3px;',
    'font-family:inherit;font-weight:500;line-height:18px;font-size:12px;',
    'font-variant-numeric:tabular-nums;color:inherit;opacity:.78;white-space:nowrap;user-select:none}',
    '.part{display:inline-flex;align-items:center;gap:5px;cursor:default}',
    'svg{width:14px;height:14px;flex:none}.ring{transform:rotate(-90deg)}',
    '@container (max-width:560px){.row{gap:13px}.part{gap:4px}.name{display:none}}',
    '@container (max-width:390px){.row{gap:9px;font-size:11px}.part{gap:3px}svg{width:12px;height:12px}}',
    '@container (max-width:330px){.row{gap:8px}.part:nth-child(-n+2)>svg{display:none}}',
    '@container (max-width:273px){.row{gap:5px;font-size:10px}.part>svg:not(.ring){display:none}}',
    '@container (max-width:220px){.row{justify-content:flex-start;overflow-x:auto;scrollbar-width:none}}'
  ].join('');
  const row = element(shadow,'div','row');
  row.setAttribute('role','group');
  row.setAttribute('aria-label','CodexPro 用量');
  function metric(path,label) {
    const el = element(row,'span','part');
    el.setAttribute('role','img');
    const svg = document.createElementNS('http://www.w3.org/2000/svg','svg');
    el.append(svg);
    svg.setAttribute('viewBox','0 0 20 20');
    svg.setAttribute('aria-hidden','true');
    const shape = (tag,attrs) => {
      const item = document.createElementNS(svg.namespaceURI,tag);
      for (const [k,v] of Object.entries({fill:'none',stroke:'currentColor','stroke-width':1.65,'stroke-linecap':'round',...attrs})) item.setAttribute(k,v);
      svg.append(item); return item;
    };
    let arc;
    if (path) shape('path',{d:path});
    else {
      svg.classList.add('ring');
      const circle = {cx:10,cy:10,r:7.5,pathLength:100};
      shape('circle',{...circle,opacity:.25});
      arc = shape('circle',{...circle,'stroke-linecap':'butt'});
    }
    let name;
    if (label) name=element(el,'span','name');
    const value = element(el,'span','value');
    return (number,title,percent,caption) => {
      if(name) name.textContent=caption || label;
      value.textContent=number;
      el.title=title; el.setAttribute('aria-label',title);
      if(arc) arc.setAttribute('stroke-dasharray',Math.min(100,percent || 0)+' 100');
    };
  }
  const speed=metric('M2 15a8 8 0 1 1 16 0M10 14l4-7M10 14h.01');
  const latency=metric('M10 2a8 8 0 1 0 0 16a8 8 0 1 0 0-16M10 5.5V10l3 2','首 Token');
  const cache=metric('M3 5a7 3 0 1 0 14 0a7 3 0 1 0-14 0M3 5v10a7 3 0 0 0 14 0V5M3 10a7 3 0 0 0 14 0','缓存命中');
  const total=metric('M10 2 18 6 10 10 2 6Z M2 10l8 4 8-4M2 14l8 4 8-4','累计');
  const context=metric();
  const compact=new Intl.NumberFormat('en-US',{notation:'compact',maximumFractionDigits:2});
  const digits=new Intl.NumberFormat('en-US');
  function sessionTitle(session) {
    if(!Number.isFinite(session?.tokens)) return '等待会话累计用量';
    const lines=['会话累计 '+digits.format(session.tokens)+' tokens'];
    for(const [key,label] of [['input','输入'],['cached','其中缓存输入'],['output','输出']]){
      if(Number.isFinite(session[key])) lines.push(label+' '+digits.format(session[key]));
    }
    return lines.join('\n');
  }
  function draw(data) {
    const rate=data.speed;
    const s=(!Number.isFinite(rate)?'--':rate<0.1?'<0.1':rate<1?rate.toFixed(1):Math.round(rate))+' tok/s';
    const rateTitle=!Number.isFinite(rate)?'等待更多用量采样或本轮完成':
      data.whole_turn?'本轮平均输出速度 '+s+'，按本轮输出量除以总耗时，含首 Token 等待、推理和工具时间':
      '本轮近似输出速度 '+s+'，按相邻用量采样估算，含工具和等待时间';
    const ms=data.ttft_ms;
    const t=Number.isFinite(ms)?(ms<1000?ms+'ms':(ms/1000).toFixed(2)+'s'):'--';
    const ttft=Number.isFinite(ms)?(data.previous_turn?'上一已完成轮次':'本轮')+'首 Token 延迟 '+digits.format(ms)+' ms':'等待任务完成后记录首 Token 延迟';
    const sum=Number.isFinite(data.session?.tokens)?compact.format(data.session.tokens):'--';
    const details=sessionTitle(data.session);
    const c=Number.isFinite(data.cache)?data.cache.toFixed(1)+'%':'--';
    const pct=data.window && data.used!=null ? 100*data.used/data.window : null;
    const p=pct==null?'--':Math.round(Math.min(100,pct))+'%';
    const tip=pct==null?'等待用量数据':data.used.toLocaleString()+' / '+data.window.toLocaleString()+' tokens';
    const next=[rateTitle,t,ttft,c,details,p,tip,data.one].join('|');
    if(next===fingerprint) return;
    fingerprint=next;
    speed(s,rateTitle);
    latency(t,ttft,0,data.previous_turn?'上轮首 Token':'首 Token');
    cache(c,(data.one?'最近一次调用':'本轮')+'输入缓存命中率 '+c,0,data.one?'单次缓存':null);
    total(sum,details);
    context(p,'上下文占用 '+p+' · '+tip,pct);
  }
  function locate() {
    const roots=Array.from(document.querySelectorAll(rootSel)).filter(visible);
    if(roots.length!==1 || document.querySelector('#codex-plus-usage-statusline')) return [];
    const r=roots[0];
    // Cloned composers keep the marker but lose the closed shadow tree.
    for(const copy of r.querySelectorAll(':scope > [data-codexpro="usage"]')){
      if(copy!==host) copy.remove();
    }
    // An explicitly empty composer marker is a transition, not permission
    // to reuse a response left on screen by the preceding conversation.
    const markers=[...r.querySelectorAll('['+attr+']')].map(n=>n.getAttribute(attr));
    if(markers.length){
      const ids=new Set(markers.map(normalize));
      return ids.size===1?[r,[...ids][0]]:[];
    }
    const pane=r.closest('[data-thread-scroll-footer]')?.parentElement || r.parentElement;
    const others=[...pane.querySelectorAll('[data-response-annotation-conversation]')].filter(visible);
    const ids=new Set(others.map(n=>normalize(n.getAttribute('data-response-annotation-conversation'))));
    return ids.size===1?[r,[...ids][0]]:[];
  }
  const observer = new MutationObserver(()=>{
    if(scheduled) return;
    scheduled=true;
    queueMicrotask(()=>{scheduled=false;if(globalThis.codexPro) scan()});
  });
  function scan(){
    if(stopped || document.hidden) return null;
    const [r,thread]=locate();
    if(!r || !thread) {
      if(id || root){ observer.disconnect(); host.remove(); root=null; id=''; revision++ }
      return null;
    }
    if(root!==r || id!==thread || host.parentElement!==r){
      observer.disconnect();
      root=r;id=thread;revision++;fingerprint='';draw({});
      if(host.parentElement!==r) r.append(host);
      observer.observe(r,{childList:true,subtree:true,attributes:true,attributeFilter:[attr,'data-composer-placement']});
      if(r.parentElement) observer.observe(r.parentElement,{childList:true});
    }
    return {id,revision};
  }
  function stop(){
    if(stopped) return;
    stopped=true;
    observer.disconnect();host.remove();document.removeEventListener('visibilitychange',scan);
    document.removeEventListener(replaceEvent,stop);
    clearInterval(timer);delete globalThis.codexPro;
  }
  let heartbeat=performance.now();
  const timer=setInterval(()=>{if(performance.now()-heartbeat>30000)stop()},10000);
  document.addEventListener(replaceEvent,stop);
  document.addEventListener('visibilitychange',scan);
  globalThis.codexPro={
    current(){heartbeat=performance.now();return scan()},
    update(payload){
      const now=scan();
      if(!now || now.id!==payload.id || now.revision!==payload.revision) return false;
      draw(payload.reading);
      return true;
    },
    stop
  };
  scan();
  return true;
})()
