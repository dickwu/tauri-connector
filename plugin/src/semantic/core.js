// Connector semantic version 1: bounded light-DOM subset, not a platform AX tree.
// Independently authored; algorithm choices and coverage: docs/adr/semantic-core-v1.md.
(() => {
  'use strict';
  const slot = '__CONNECTOR_SEMANTIC__';
  if (window[slot]?.version === '1') return window[slot];
  const normalize = value => String(value ?? '').replace(/\s+/gu, ' ').trim();
  const roles = new Set(('alert alertdialog application article banner blockquote button caption cell checkbox code columnheader combobox complementary contentinfo definition deletion dialog directory document emphasis feed figure form generic grid gridcell group heading img insertion link list listbox listitem log main marquee math menu menubar menuitem menuitemcheckbox menuitemradio meter navigation none note option paragraph presentation progressbar radio radiogroup region row rowgroup rowheader scrollbar search searchbox separator slider spinbutton status strong subscript suggestion superscript switch tab table tablist tabpanel term textbox time timer toolbar tooltip tree treegrid treeitem').split(' '));
  const contentRoles = new Set(('button cell checkbox columnheader gridcell heading link menuitem menuitemcheckbox menuitemradio option radio row rowheader switch tab tooltip treeitem').split(' '));
  const prohibitedNames = new Set(['caption','code','deletion','emphasis','generic','insertion','none','paragraph','presentation','strong','subscript','superscript']);
  const coverage = Object.freeze({algorithm:'connector_light_dom_subset',name:'ordered_idrefs_html_labels_alt_and_contents',description:'describedby_description_title',ariaOwns:'bounded_cycle_safe',shadowDom:'unsupported',iframe:'unsupported',generatedContent:'unsupported',platformAccessibilityTree:'unobserved'});
  const none = Object.freeze([]);
  const fail = (code,message) => {const error=new Error(message);error.code=code;error.stage='locating';throw error;};
  const attr = (el,key) => el?.getAttribute?.(key) ?? null;
  const tag = el => String(el?.tagName || '').toLowerCase();
  const isConnectorOwned = el => Boolean(el?.closest?.('[data-connector-picker-ui][data-connector-owned="picker"]'));
  const doc = el => el?.ownerDocument || document;
  const now = () => typeof performance === 'object' ? performance.now() : Date.now();
  // One traversal: what it may still spend, and what it learned about elements.
  // The caches hold only while the page stays the same, so no scan outlives the
  // call it serves. With `clip`, a name that reaches the text or depth limit ends
  // there (`cut`) instead of failing. A `page` scan looks labels and marks up for
  // the whole page at once, because asking per element costs a search each time.
  function newScan({maxNodes=5000,timeoutMs=100,until=now()+timeoutMs,clip=false,page=false,labels=null}={}) {
    return {nodes:0,chars:0,maxNodes,maxDepth:64,maxChars:65536,until,clip,page,cut:false,spent:false,exposure:new Map(),labels,secrets:null,showsInvisible:false};
  }
  function limits(options,maxNodes,timeoutMs) {
    const within=(value,fallback,max)=>Math.min(max,Math.max(1,value||fallback));
    return {maxNodes:within(options.maxNodes,maxNodes,200000),timeoutMs:within(options.timeoutMs,timeoutMs,5000)};
  }
  const exceeded = () => fail('semantic_budget_exceeded','Semantic traversal exceeded its node, depth or time budget');
  // Reading the clock costs more than visiting a node, so only do it now and then.
  const overspent = b => ++b.nodes>b.maxNodes||(b.nodes&31)===0&&now()>b.until;
  function charge(b) {if(overspent(b))exceeded();}
  // Whether a name may go on to one more element.
  function spend(b,depth) {
    if(b.cut)return false;
    if(overspent(b))b.spent=true;
    else if(depth<=b.maxDepth)return true;
    b.cut=true;
    if(!b.clip)exceeded();
    return false;
  }
  function takeText(value,b) {
    value=String(value||'');b.chars+=value.length;
    if(b.chars<=b.maxChars)return value;
    if(!b.clip)fail('semantic_budget_exceeded','Semantic text exceeded its character budget');
    b.cut=true;
    return value.slice(0,Math.max(0,value.length+b.maxChars-b.chars));
  }
  const inputRoles = new Map(Object.entries({button:'button',submit:'button',reset:'button',image:'button',checkbox:'checkbox',radio:'radio',range:'slider',number:'spinbutton',search:'searchbox'}));
  const rolelessInputs = new Set(['hidden','password','file','color','date','datetime-local','month','time','week']);
  const tagRoles = new Map(Object.entries({button:'button',textarea:'textbox',dialog:'dialog',option:'option',optgroup:'group',img:'img',h1:'heading',h2:'heading',h3:'heading',h4:'heading',h5:'heading',h6:'heading',ul:'list',ol:'list',li:'listitem',table:'table',tbody:'rowgroup',thead:'rowgroup',tfoot:'rowgroup',tr:'row',td:'cell',nav:'navigation',main:'main',article:'article',aside:'complementary',progress:'progressbar',meter:'meter',fieldset:'group',figure:'figure',summary:'button',output:'status',hr:'separator',search:'search'}));
  const inputType = el => String(el.type||attr(el,'type')||'text').toLowerCase();
  function implicitRole(el) {
    const t=tag(el);
    if(t==='input'){const type=inputType(el);return inputRoles.get(type)||(rolelessInputs.has(type)?null:'textbox');}
    if(t==='select')return el.multiple||el.size>1?'listbox':'combobox';
    if(t==='a'||t==='area')return el.hasAttribute('href')?'link':null;
    if(t==='img'&&attr(el,'alt')==='')return 'presentation';
    if(t==='th')return attr(el,'scope')==='row'||attr(el,'scope')==='rowgroup'?'rowheader':'columnheader';
    if(t==='header'||t==='footer')return el.closest?.('article,aside,main,nav,section')?null:t==='header'?'banner':'contentinfo';
    if(t==='form'||t==='section')return attr(el,'aria-label')||attr(el,'aria-labelledby')||attr(el,'title')?(t==='form'?'form':'region'):null;
    return tagRoles.get(t)||null;
  }
  function getRole(el) {
    const explicit=attr(el,'role');
    if(explicit)for(const token of normalize(explicit).split(' '))if(roles.has(token)) {
      if((token==='none'||token==='presentation') && (el.tabIndex>=0 || ['button','input','select','textarea'].includes(tag(el)) || (tag(el)==='a'&&el.hasAttribute('href'))))return implicitRole(el);
      return token;
    }
    return implicitRole(el);
  }
  // Selectors for every element implicitRole() can give a role, by role, so a
  // lookup visits those instead of the whole page.
  const roleSelectors = new Map();
  for(const [selector,role] of [...tagRoles,...[...inputRoles.values(),'textbox'].map(role=>['input',role]),['select','listbox'],['select','combobox'],['a[href]','link'],['area[href]','link'],['img','presentation'],['th','rowheader'],['th','columnheader'],['header','banner'],['footer','contentinfo'],['form','form'],['section','region']])
    roleSelectors.set(role,(roleSelectors.get(role)||new Set()).add(selector));
  // What an element hides by itself; `exposed` adds what its ancestors hide.
  function concealed(el,b) {
    // `=== true`: a form control named "hidden" replaces its form's property.
    if(el.hidden===true||attr(el,'aria-hidden')==='true'||el.hasAttribute('inert'))return true;
    const style=getComputedStyle(el);
    return style.display==='none'||style.contentVisibility==='hidden'||(style.visibility==='hidden'||style.visibility==='collapse')&&!b.showsInvisible;
  }
  function exposed(el,b) {
    const unknown=[];let shown=true;
    for(let current=el;current?.nodeType===1;current=current.parentElement) {
      const known=b.exposure.get(current);
      if(known!==undefined){shown=known;break;}
      unknown.push(current);
    }
    while(unknown.length){const current=unknown.pop();shown=shown&&!concealed(current,b);b.exposure.set(current,shown);}
    return shown;
  }
  function isAccessibilityExposed(el) {return Boolean(el&&el.isConnected!==false&&!isConnectorOwned(el)&&exposed(el,newScan()));}
  function isVisible(el) {
    if(!el||el.isConnected===false||!el.getClientRects().length)return false;
    for(let current=el;current?.nodeType===1;current=current.parentElement) {
      const style=getComputedStyle(current);
      if(style.display==='none'||style.visibility==='hidden'||style.visibility==='collapse'||Number(style.opacity)===0)return false;
    }
    const r=el.getBoundingClientRect();return r.width>0&&r.height>0;
  }
  function isEnabled(el) {return Boolean(el&&el.isConnected!==false&&!el.matches?.(':disabled')&&!el.closest?.('[inert],[aria-disabled="true"]'));}
  function isEditable(el) {
    if(!isEnabled(el)||el.readOnly||attr(el,'aria-readonly')==='true')return false;
    if(tag(el)==='textarea')return true;
    if(tag(el)==='input')return ['text','search','tel','url','email','password','number'].includes(String(el.type||'text'));
    return Boolean(el.isContentEditable&&!el.closest?.('[contenteditable="false"]'));
  }
  function checkActionability(el,operation='click') {
    const visible=isVisible(el),enabled=isEnabled(el),editable=isEditable(el);
    const state={connected:Boolean(el&&el.isConnected!==false),visible,enabled,editable,inViewport:false,receivesEvents:false};
    if(!el||!visible)return {...state,actionable:false,reason:'not_visible'};
    const r=el.getBoundingClientRect(),view=doc(el).defaultView||window;
    const left=Math.max(0,r.left),right=Math.min(view.innerWidth,r.right),top=Math.max(0,r.top),bottom=Math.min(view.innerHeight,r.bottom);
    state.inViewport=right>left&&bottom>top;
    if(state.inViewport){const hit=doc(el).elementFromPoint((left+right)/2,(top+bottom)/2);state.receivesEvents=Boolean(hit&&(hit===el||el.contains(hit)));}
    const edit=['fill','type','edit'].includes(operation);
    return {...state,actionable:enabled&&(!edit||editable)&&state.inViewport&&state.receivesEvents,reason:!enabled?'disabled':edit&&!editable?'not_editable':!state.inViewport?'outside_viewport':!state.receivesEvents?'covered':null};
  }
  function references(el,key) {
    const ids=attr(el,key);
    return ids?[...new Set(normalize(ids).split(' '))].map(id=>doc(el).getElementById(id)).filter(Boolean):none;
  }
  function ownedChildren(el) {
    const children=Array.from(el.children||[]);
    for(const child of references(el,'aria-owns'))if(child!==el&&!child.contains?.(el)&&!children.includes(child))children.push(child);
    return children;
  }
  function getAccessibleChildren(el,options={}) {
    const seen=new Set(options.visited||[]);seen.add(el);const b=newScan(limits(options,5000,100)),result=[];
    const visit=(child,depth)=>{if(!spend(b,depth)||seen.has(child))return;seen.add(child);if(isConnectorOwned(child)||!exposed(child,b))return;const role=getRole(child);if(role==='none'||role==='presentation'){for(const nested of ownedChildren(child))visit(nested,depth+1);}else result.push(child);};
    for(const child of ownedChildren(el))visit(child,0);
    return result;
  }
  // `label.control` answers for every element at once what `el.labels` finds by
  // searching the whole page again for each.
  function addLabels(labels,root) {
    for(const label of root.querySelectorAll('label')) {
      const control=label.control;
      if(control&&'labels' in control){if(labels.has(control))labels.get(control).push(label);else labels.set(control,[label]);}
    }
    return labels;
  }
  function labelsOf(el,b) {
    if(!b.page)return Array.from(el.labels||none);
    return (b.labels??=addLabels(new Map(),document)).get(el)||none;
  }
  const captions = new Map(Object.entries({fieldset:'LEGEND',figure:'FIGCAPTION',table:'CAPTION',svg:'title'}));
  function computeName(el,b,seen,depth=0,referenced=false,contents=false,includeHidden=false) {
    if(!el||seen.has(el)||!spend(b,depth))return '';
    seen.add(el);
    if(!includeHidden&&!exposed(el,b))return '';
    const role=getRole(el);
    if(!contents&&!referenced&&prohibitedNames.has(role))return '';
    const nameOf=ref=>computeName(ref,b,seen,depth+1,true,true,!exposed(ref,b));
    const refs=referenced?none:references(el,'aria-labelledby');
    if(refs.length)return normalize(refs.map(nameOf).join(' '));
    const label=normalize(attr(el,'aria-label'));if(label)return takeText(label,b);
    const labels=referenced?none:labelsOf(el,b);
    if(labels.length)return normalize(labels.map(nameOf).join(' '));
    const t=tag(el),type=t==='input'?inputType(el):null;
    if(t==='img'||type==='image'){const alt=attr(el,'alt');if(alt!==null)return takeText(normalize(alt),b);}
    if(['button','submit','reset'].includes(type))return takeText(normalize(el.value||attr(el,'value')||(type==='submit'?'Submit':type==='reset'?'Reset':'')),b);
    const caption=captions.get(t);
    if(caption){const child=Array.from(el.children||[]).find(child=>child.tagName===caption);if(child)return computeName(child,b,seen,depth+1,true,true);}
    if((contents||referenced||contentRoles.has(role))&&!holdsTypedSecret(el)) {
      const parts=[];
      for(let child=el.firstChild;child&&!b.cut;child=child.nextSibling) {
        if(child.nodeType===3)parts.push(takeText(child.textContent,b));
        else if(child.nodeType===1)parts.push(computeName(child,b,seen,depth+1,referenced,true,includeHidden));
      }
      // Minimal DOM shims used by legacy unit tests do not expose childNodes.
      if(!el.childNodes&&el.textContent)parts.push(takeText(el.textContent,b));
      for(const child of references(el,'aria-owns'))if(child!==el&&!child.contains?.(el))parts.push(computeName(child,b,seen,depth+1,referenced,true,includeHidden));
      const value=normalize(parts.join(' '));if(value||b.cut)return value;
    }
    const title=normalize(attr(el,'title'));if(title)return takeText(title,b);
    // Explicit compatibility fallback; coverage is a subset, not full AccName.
    if(t==='input'||t==='textarea')return takeText(normalize(attr(el,'placeholder')),b);
    return '';
  }
  const getAccessibleName=el=>computeName(el,newScan(),new Set());
  function computeDescription(el,b,name) {
    const refs=references(el,'aria-describedby');
    if(refs.length){const seen=new Set([el]);return normalize(refs.map(ref=>computeName(ref,b,seen,0,true,true,!exposed(ref,b))).join(' '));}
    if(el.hasAttribute('aria-description'))return normalize(attr(el,'aria-description')).slice(0,65536);
    const title=normalize(attr(el,'title'));return title&&title!==(name??getAccessibleName(el))?title:'';
  }
  const getAccessibleDescription=el=>computeDescription(el,newScan());
  function labelTexts(el,b) {
    const nameOf=ref=>computeName(ref,b,new Set([el]),0,true,true,!exposed(ref,b));
    const texts=labelsOf(el,b).map(nameOf);
    if(attr(el,'aria-label'))texts.push(normalize(attr(el,'aria-label')));
    const refs=references(el,'aria-labelledby');if(refs.length)texts.push(normalize(refs.map(nameOf).join(' ')));
    return [...new Set(texts.map(normalize).filter(Boolean))];
  }
  const getLabelTexts=el=>labelTexts(el,newScan());
  function getAriaStates(el) {
    const states={};
    for(const key of ['disabled','checked','expanded','selected','pressed','invalid','required','readonly','busy','modal']) {
      const value=attr(el,'aria-'+key);if(value!==null&&value!=='')states[key]=value==='true'?true:value==='false'?false:(key==='checked'||key==='pressed')&&value==='mixed'?'mixed':key==='invalid'&&['grammar','spelling'].includes(value)?value:true;
      else if(key==='disabled'&&el.matches?.(':disabled'))states[key]=true;
      else if(key==='checked'&&tag(el)==='input'&&['checkbox','radio'].includes(el.type))states[key]=el.indeterminate?'mixed':Boolean(el.checked);
      else if(key==='selected'&&tag(el)==='option')states[key]=Boolean(el.selected);
      else if(key==='required'&&el.required)states[key]=true;
      else if(key==='readonly'&&el.readOnly)states[key]=true;
    }
    return states;
  }
  const literal=value=>value&&typeof value==='object'&&Object.prototype.hasOwnProperty.call(value,'literal')?value.literal:value;
  function string(value,field) {value=literal(value);if(typeof value!=='string'||!value.trim())fail('invalid_spec',field+' must be a nonempty string');return value;}
  const quoted=value=>'"'+value.replace(/["\\]/gu,'\\$&').replace(/[\n\r\f]/gu,c=>'\\'+c.charCodeAt(0).toString(16)+' ')+'"';
  // A superset of the elements a locator can match, for the browser to find.
  // Every candidate is still checked against the whole locator.
  function candidateSelector(by,value,attribute,identity,b) {
    if(by==='css')return value;
    const selectors=by==='testId'?['[data-testid='+quoted(value)+']']
      :by==='role'?['[role*='+quoted(value)+']',...(roleSelectors.get(value)||none)]
      :['[aria-label]','[aria-labelledby]','button','input','meter','output','progress','select','textarea'];
    if(by==='label') {
      b.labels??=addLabels(new Map(),document);
      for(const control of b.labels.keys())if(tag(control).includes('-'))selectors.push(CSS.escape(tag(control)));
    }
    const entity=attribute&&/^[a-z][\w-]*$/iu.test(attribute)?'['+attribute+'='+quoted(identity)+']':'';
    return [...new Set(selectors)].map(selector=>selector+entity).join(',');
  }
  // A name that was cut short cannot equal the expected one unless it agrees so
  // far; then nobody can tell, and the lookup must not guess.
  function hasName(el,expected,b) {
    b.clip=true;b.cut=false;b.chars=0;
    const text=computeName(el,b,new Set()),cut=b.cut;
    b.clip=b.cut=false;
    if(b.spent||cut&&expected.startsWith(text))exceeded();
    return !cut&&text===expected;
  }
  function resolveCandidates(locator,scope=document,options={}) {
    const b=newScan({...limits(options,200000,1000),page:true});
    function resolve(query,root,depth,limit) {
      charge(b);if(!query||typeof query!=='object'||Array.isArray(query))fail('invalid_spec','A structured locator is required');
      if(depth>4)fail('invalid_spec','Locator scope exceeds four levels');
      if(query.shadowDom||query.frame||query.iframe||root?.nodeType===11||root?.ownerDocument&&root.ownerDocument!==document)fail('unsupported_feature','Shadow DOM and iframe locator boundaries are unsupported');
      const by=query.by,value=string(query.value,'target.value');if(!['role','label','testId','css'].includes(by))fail('unsupported_feature','Unsupported locator kind');
      if(query.scope){const scopes=resolve(query.scope,root,depth+1,1);if(scopes.length>1)fail('ambiguous_target','Strict scope matched multiple elements');if(!scopes.length)return [];root=scopes[0];}
      const expected=query.name===undefined?null:normalize(string(query.name,'target.name'));
      const attribute=query.entity?string(query.entity.attribute,'target.entity.attribute'):null;
      const identity=query.entity?string(query.entity.value,'target.entity.value'):null;
      const label=normalize(value);
      let candidates;try{candidates=root.querySelectorAll(candidateSelector(by,value,attribute,identity,b));}catch(_){fail('invalid_spec','Invalid CSS locator');}
      const result=[];
      for(const el of candidates) {
        charge(b);b.chars=0;
        if(el.isConnected===false||isConnectorOwned(el))continue;
        if(by==='testId'&&attr(el,'data-testid')!==value)continue;
        if(attribute&&attr(el,attribute)!==identity)continue;
        if(by==='role'&&(getRole(el)!==value||!exposed(el,b)))continue;
        if(by==='label'&&(!exposed(el,b)||!labelTexts(el,b).includes(label)))continue;
        if(expected!==null&&!hasName(el,expected,b))continue;
        result.push(el);
        if(result.length>limit)break;
      }
      return result;
    }
    return resolve(locator,scope,0,options.limit>0?options.limit:Infinity);
  }
  const sensitiveName=value=>/(?:^|[^a-z0-9])(?:password|passwd|secret|token|auth|authorization|authentication|cookie|credential|api[-_]?key|one[-_]?time[-_]?code)(?:$|[^a-z0-9])/iu.test(String(value||'').replace(/([a-z])([A-Z])/gu,'$1-$2'));
  // The field whose value an element shows: itself, or the editor it is a part of.
  // A secret-looking id, name or autocomplete token of a field means the value is
  // a secret; on any other element (`auth-tabs`, `token-list`) it is only a name.
  const pressedInputs=new Set(['button','submit','reset','image','checkbox','radio','range','color']);
  function fieldOf(el) {
    const t=tag(el);
    if(t==='input')return pressedInputs.has(inputType(el))?null:el;
    if(t==='textarea'||t==='select')return el;
    return el.isContentEditable?el.closest('[contenteditable]')||el:null;
  }
  // An app may write only the name of our own mark. React writes ="false" for `false`.
  const marked='input[type="password"],[data-sensitive="true"],[data-connector-sensitive]:not([data-connector-sensitive="false"])';
  // Elements that can repeat the text of a password field or of an element marked
  // sensitive: `holds` through their content, `names` through a label or an ARIA
  // reference. Following the marks outwards costs a page without any one query.
  function findSecrets(root,{holds,names}={holds:new Set(),names:new Set()}) {
    const hold=el=>{for(let current=el;current&&!holds.has(current);current=current.parentElement)holds.add(current);};
    for(const el of root.querySelectorAll(marked))hold(el);
    if(!holds.size)return {holds,names};
    const secret=el=>holds.has(el)||Boolean(el.closest(marked)),links=[];
    for(const el of root.querySelectorAll('[aria-labelledby],[aria-describedby]'))links.push([el,[...references(el,'aria-labelledby'),...references(el,'aria-describedby')],true]);
    for(const el of root.querySelectorAll('[aria-owns]'))links.push([el,references(el,'aria-owns'),false]);
    for(const label of root.querySelectorAll('label'))if(label.control)links.push([label.control,[label],true]);
    // One reference can lead to the next, so repeat until nothing new turns up.
    for(let before=-1;before!==holds.size+names.size;) {
      before=holds.size+names.size;
      for(const [el,targets,named] of links)if(targets.some(secret)){hold(el);if(named)names.add(el);}
    }
    return {holds,names};
  }
  function drawsSecret(el,b) {
    if(el.closest?.(marked))return true;
    if(!b.secrets){const root=el.getRootNode?.();b.secrets=findSecrets(!b.page&&root?.querySelectorAll?root:document);}
    const {holds,names}=b.secrets;
    // An element whose name cannot come from its content (body, main, a form, a
    // generic div) only leaks through captions and references, so a password field
    // inside it does not make its own label sensitive.
    return names.has(el)||holds.has(el)&&(nameFromContent(el)||Array.from(el.children).some(child=>captionTags.has(child.tagName)&&holds.has(child)));
  }
  const captionTags=new Set(captions.values());
  const contentTags=new Set(['label','summary','output','legend','figcaption','caption']);
  const nameFromContent=el=>contentRoles.has(getRole(el))||contentTags.has(tag(el));
  // Whether the element's own name or description must not be shown.
  const isNameSensitive=el=>Boolean(el)&&drawsSecret(el,newScan());
  const holdsTypedSecret=el=>{const field=fieldOf(el);return Boolean(field)&&['id','name','autocomplete'].some(key=>sensitiveName(attr(field,key)));};
  // Whether its value, text or the given attribute must not be shown.
  const isSensitive=(el,attribute)=>Boolean(el)&&(sensitiveName(attribute)||holdsTypedSecret(el)||isNameSensitive(el));
  function bounded(value,maxBytes=512) {
    const source=String(value||''),parts=[];let bytes=0;
    for (const character of source) {
      const length=new TextEncoder().encode(character).length;
      if (bytes+length>maxBytes) return {value:parts.join(''),truncated:true};
      parts.push(character);bytes+=length;
    }
    return {value:source,truncated:false};
  }
  function describe(el) {
    const sensitive=isNameSensitive(el),role=getRole(el),warnings=[];
    const read=fn=>{
      if (sensitive) return {...bounded('[redacted]'),source:'redacted'};
      try {return {...bounded(fn(el)),source:'computed'};}
      catch(error) {if(error.code!=='semantic_budget_exceeded')throw error;warnings.push('semantic_budget_exceeded');return {value:'',truncated:true,source:'unavailable'};}
    };
    const name=read(getAccessibleName),description=read(getAccessibleDescription);
    return {tag:bounded(tag(el),128).value,role,name:name.value,description:description.value,states:getAriaStates(el),semanticVersion:'1',accessibilityExposed:isAccessibilityExposed(el),visible:isVisible(el),sensitive,redacted:sensitive,truncated:name.truncated||description.truncated,sources:{role:role?'computed':'unsupported',name:name.source,description:description.source},warnings:[...new Set(warnings)],coverage};
  }
  function locatorCandidates(el) {
    if(!el||el.isConnected===false||isConnectorOwned(el)||isNameSensitive(el)||el.getRootNode?.()!==undefined&&el.getRootNode()!==document)return [];
    const candidates=[],locators=[];let entity;
    for(const attribute of ['data-entity-id','data-record-id','data-row-key','data-id','data-key']){const value=attr(el,attribute);if(value&&value.length<=256&&!sensitiveName(attribute)){entity={attribute,value};break;}}
    const role=getRole(el),testId=attr(el,'data-testid');
    let name='';try{name=getAccessibleName(el);}catch(error){if(error.code!=='semantic_budget_exceeded')throw error;}
    if(testId&&testId.length<=256)locators.push({by:'testId',value:testId});
    if(role&&name&&name.length<=256)locators.push({by:'role',value:role,name});
    if(el.id&&el.id.length<=256)locators.push({by:'css',value:'#'+CSS.escape(el.id)});
    const path=[];let current=el;
    while(current&&current.nodeType===1&&path.length<12){let part=tag(current);if(!/^[a-z][a-z0-9-]*$/u.test(part))break;const parent=current.parentElement;if(parent){const siblings=Array.from(parent.children).filter(x=>x.tagName===current.tagName);if(siblings.length>1)part+=':nth-of-type('+(siblings.indexOf(current)+1)+')';}path.unshift(part);current=parent;}
    if(path.length&&current===null)locators.push({by:'css',value:path.join(' > ')});
    for(const locator of locators){if(entity)locator.entity=entity;try{const matches=resolveCandidates(locator,document,{limit:1});if(matches.length===1&&matches[0]===el)candidates.push({locator,verified:true,matchCount:1,semanticVersion:'1',reason:'unique_same_element',stability:entity?'entity_bound':'current_document_only'});}catch(_){/* A candidate is never verified by fallback or first match. */}}
    return candidates;
  }
  // The identity of a ref is this document's random prefix and the number of the
  // ref: a ref of an earlier page never finds an element of this one.
  const documentId = Math.random().toString(36).slice(2,10);
  const refEpoch = () => window.__CONNECTOR_BOOTSTRAP__?.pageEpoch || documentId;
  // A ref works for as long as its element is in the page and unchanged, however
  // many there are. After that it fails: it cannot rebind via a CSS fallback, and
  // no other element ever gets its number. Page-local, and never exported with raw
  // identity attributes.
  const refRecords = new Map(), refsOf = new WeakMap(), MAX_REFS = 20000;
  // `inStep` once the plugin has read this page: only then are all numbers of
  // earlier pages below `nextRef`.
  let nextRef = 0, inStep = false;
  // Remembering an element must not keep a removed part of the page in memory.
  const weakly = typeof WeakRef === 'function' ? element => new WeakRef(element) : element => ({deref:() => element});
  const identityAttributes = ['id','data-entity-id','data-record-id','data-row-key','data-id','data-key','data-testid'];
  function fingerprint(element,role,name) {
    const start = text => text.length > 512 ? text.slice(0,512)+'…'+text.length : text;
    const parts = [tag(element),role,start(name)];
    for (const key of identityAttributes) {
      const value = attr(element,key);
      if (value !== null) parts.push(key,start(value));
    }
    return JSON.stringify(parts);
  }
  // Counts an element and all above it as shown, whatever hides them.
  function show(element,b) {
    for (let current = element;current;current = current.parentElement) b.exposure.set(current,true);
    // Empty if the browser does not render the element, in a `meter` for example.
    b.showsInvisible = /^(?:hidden|collapse)$/.test(getComputedStyle(element).visibility);
    return b;
  }
  // The name the element has when it is shown: an element hidden since then is
  // still the same one, and acting on it says that it is not visible.
  const shownName = (element,options) => computeName(element,show(element,newScan({maxNodes:200000,timeoutMs:1000,clip:true,...options})),new Set());
  // The ref of an element: the one it has, or the next number if it is new or has
  // changed.
  function rememberElement(element,role,name) {
    const print = fingerprint(element,role,name), pageEpoch = refEpoch(), held = refsOf.get(element);
    const record = refRecords.get(held?.identity);
    if (record?.print === print && record.pageEpoch === pageEpoch) return held;
    const number = nextRef++, given = {ref:'e'+number,identity:documentId+'.'+number};
    refsOf.set(element,given);
    refRecords.set(given.identity,{element:weakly(element),print,pageEpoch});
    return given;
  }
  // Makes room before a read, oldest first. Only refs whose element is gone or has
  // a newer ref go, so a page with more controls than MAX_REFS keeps all of theirs.
  function forgetDeadRefs() {
    for (const [identity,record] of refRecords) {
      if (refRecords.size <= MAX_REFS) return;
      const element = record.element.deref();
      if (!element?.isConnected || refsOf.get(element).identity !== identity) refRecords.delete(identity);
    }
  }
  const rememberRef = element => ({...rememberElement(element,getRole(element),shownName(element)),semanticVersion:'1',pageEpoch:refEpoch()});
  // Refs of older plugins also carry the semantic version and page epoch; those
  // must match when present.
  function resolveRef(identity,context) {
    const {semanticVersion,pageEpoch} = context || {}, record = refRecords.get(identity);
    if (!record || (semanticVersion ?? '1') !== '1' || (pageEpoch ?? record.pageEpoch) !== record.pageEpoch || record.pageEpoch !== refEpoch() || window[slot] !== api) return null;
    const element = record.element.deref();
    if (!element?.isConnected || isConnectorOwned(element)) return null;
    return fingerprint(element,getRole(element),shownName(element)) === record.print ? element : null;
  }
  function clearRefs() {refRecords.clear();inStep = false;}
  window.addEventListener?.('pagehide',clearRefs);
  // For the snapshot engine: one clipped scan shared by every element it reads,
  // until the clock reaches `until`. A `scope` counts as shown, because the caller
  // asked for exactly this part of the page. `refStart` is the first number that
  // no earlier page of this window has used. The plugin always says it; an app
  // that takes its own snapshots cannot.
  function openScan({scope,until,refStart}) {
    const b = newScan({maxNodes:Infinity,until,clip:true,page:true});
    // Inside a hidden scope, a name read here can differ from the one that the
    // lookup of a ref computes, so its refs get the latter.
    const hidden = scope && !isAccessibilityExposed(scope);
    if (scope) show(scope,b);
    if (refStart !== undefined) {
      // What the app has numbered before may have numbers of an earlier page.
      if (refStart && !inStep) refRecords.clear();
      inStep = true;
      nextRef = Math.max(nextRef,refStart);
    }
    forgetDeadRefs();
    return {
      exposed:element => exposed(element,b),
      holdsTypedSecret,
      // Labels and marks inside an open shadow tree are not found from outside.
      enterShadow(root) {
        addLabels(b.labels ??= addLabels(new Map(),document),root);
        findSecrets(root,b.secrets ??= findSecrets(document));
      },
      // Null once the time is up; a name cut short by it would be wrong.
      read(element) {
        b.cut = false;b.chars = 0;
        const text = computeName(element,b,new Set()), cut = b.cut;
        b.cut = false;b.chars = 0;
        const description = computeDescription(element,b,text);
        if (b.spent) return null;
        const redacted = drawsSecret(element,b);
        return {text,redacted,name:redacted ? '[redacted]' : cut ? text+'…' : text,description:redacted && description ? '[redacted]' : description};
      },
      remember:hidden ? (element,role) => rememberElement(element,role,shownName(element,{page:true,labels:b.labels})) : rememberElement
    };
  }
  function dispose() {
    clearRefs();
    window.removeEventListener?.('pagehide',clearRefs);
    if (window[slot] === api) delete window[slot];
  }
  const api=Object.freeze({version:'1',semanticVersion:'1',coverage,normalize,isConnectorOwned,getRole,getAccessibleName,getAccessibleDescription,getAriaStates,getAccessibleChildren,isAccessibilityExposed,isVisible,isEnabled,isEditable,checkActionability,resolveCandidates,getLabelTexts,isSensitive,isNameSensitive,describe,locatorCandidates,rememberRef,resolveRef,clearRefs,openScan,dispose});
  Object.defineProperty(window,slot,{value:api,configurable:true,writable:false});return api;
})()
