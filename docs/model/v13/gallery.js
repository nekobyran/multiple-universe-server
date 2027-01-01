import * as THREE from 'three'
import { OrbitControls } from './lib/OrbitControls.js'
import { GLTFLoader } from './lib/GLTFLoader.js'

const cast = [
  ['rookie', 'Rookie', '萌新'],
  ['phantom', 'Phantom', '幻灵'],
  ['nightingale', 'Nightingale', '夜莺'],
  ['wind', 'Wind', '风声'],
  ['web', 'Web', '网虫'],
  ['mouse', 'Kaimouse', '铠鼠'],
  ['heavy', 'Heavy', '大家伙'],
  ['firefly', 'Firefly', '火萤'],
  ['pilot', 'Pilot', '铁驭']
]
const motions = [
  ['Idle', 'Idle'], ['StudioWalk', 'Studio walk'], ['Pirouette', 'Pirouette'],
  ['PortDeBras', 'Port de bras'], ['Charleston', 'Charleston'],
  ['Walk', 'Walk'], ['Run', 'Run'], ['Expression', 'Expressions']
]
const release = 'https://github.com/nekobyran/multiple-universe-core-v7/releases/download/'
const library = [
  ['Sprint', 'Sprint'], ['Turn_L','Turn left'], ['Turn_R','Turn right'],
  ['Strafe_L','Step left'], ['Strafe_R','Step right'], ['Backstep','Backstep'],
  ['Jump','Jump'], ['Crouch','Crouch'], ['CrouchIdle','Crouched idle'], ['Rise','Stand up'],
  ['Takeoff','Takeoff'], ['Hover','Hover'], ['Fly','Fly'], ['Land','Land'], ['Talk','Talk'],
  ['Start','Start walking'], ['Stop','Stop walking'], ['RunStart','Start running'], ['RunStop','Stop running']
]
const el = id => document.getElementById(id)
const canvas = document.querySelector('canvas')
const status = el('loading')
const time = el('time')
const play = el('play')
const loader = new GLTFLoader()
const scene = new THREE.Scene()
const camera = new THREE.PerspectiveCamera(28, 1, .007, 35)
let renderer, controls, model, mixer, head, animation, preset, request
let playing = !matchMedia('(prefers-reduced-motion: reduce)').matches
let selected = 'Idle'
const mood = el('mood')
let expression = new URLSearchParams(location.search).get('expression') || 'auto'
let face, faceSnapshot, expressionValues

function chooseExpression(code, zoom) {
  expression = code
  mood.value = code
  el('moodReset').disabled = code === 'auto'
  expressionValues = null
  if (code !== 'auto') {
    expressionValues = new Float32Array(face.morphTargetInfluences.length)
    const weights = model.userData.expressionPresets[code]?.weights || {}
    for (const [name, weight] of Object.entries(weights)) {
      expressionValues[face.morphTargetDictionary[name]] = weight
    }
    if (zoom) frame('face')
  }
  if (location.protocol !== 'file:') {
    const url = new URL(location.href)
    if (code === 'auto') url.searchParams.delete('expression')
    else url.searchParams.set('expression', code)
    history.replaceState(null, '', url)
  }
  document.body.dataset.expression = code
}

function bindExpressions(poses) {
  model.userData.expressionPresets = poses
  face = model.getObjectByName('Face')
  faceSnapshot = new Float32Array(face.morphTargetInfluences.length)
  mood.length = 2
  for (const [code, pose] of Object.entries(poses)) {
    mood.add(new Option(document.documentElement.lang.startsWith('zh') ? pose.cn : pose.en, code))
  }
  mood.disabled = false
  chooseExpression(expression === 'neutral' || Object.hasOwn(poses, expression) ? expression : 'auto', false)
}
let wings = []
let wingMode = 'auto'
let wingSize = .002
let wingMix = 0
let servo = []
const deployed = new THREE.Quaternion()
const prefersStill = matchMedia('(prefers-reduced-motion: reduce)')

function changeWings(mode) {
  wingMode = mode
  press('wingModes', mode)
}

function bindWings(root, config) {
  wings = []
  el('wings').hidden = !config
  wingSize = .002
  wingMix = 0
  changeWings('auto')
  if (!config) return
  root.traverse(obj => {
    if (config.roots.includes(obj.userData.name)) wings.push(obj)
  })
  if (wings.length !== config.roots.length) throw new Error('Wing joint missing')
}

function showWings(dt) {
  if (!servo.length) return
  const target = wingMode === 'open' ? 1 : .002
  const step = prefersStill.matches ? 1 : 1 - Math.exp(-dt * 11)
  wingSize += (target - wingSize) * step
  wingMix += ((wingMode === 'auto' ? 0 : 1) - wingMix) * step
  for (const {bone, scale, orientation} of servo) {
    const size = THREE.MathUtils.lerp(scale.evaluate(animation.time)[0], wingSize, wingMix)
    bone.scale.setScalar(size)
    bone.quaternion.fromArray(orientation.evaluate(animation.time)).slerp(deployed, wingMix)
  }
}
let close = false
let height = 1.7
const offset = new THREE.Vector3()
const focus = new THREE.Vector3()
const normal = new THREE.Vector3(0, 1, 0)
const overlay = (message = '') => {
  status.textContent = message
  status.hidden = !message
}

function buttons(parent, options, onClick) {
  for (const [key, label] of options) {
    const button = document.createElement('button')
    button.dataset.key = key
    button.textContent = label
    if (parent === 'cast') {
      const actor = cast.find(item => item[0] === key)
      button.title = key === 'mouse' ? '铠鼠 · 凯鼠' : actor[2]
    }
    button.onclick = () => onClick(key)
    el(parent).append(button)
  }
}

function press(group, key) {
  for (const item of el(group).children) {
    item.setAttribute('aria-pressed', String(item.dataset.key === key))
  }
}

function character(key) {
  const i = cast.findIndex(c => c[0] === key)
  const [, name, cn] = cast[i]
  const nativeName = document.createElement('em')
  nativeName.textContent = cn
  nativeName.lang = 'zh'
  el('title').replaceChildren(name + ' ', nativeName)
  el('serial').textContent = String(i + 1).padStart(2, '0')
  el('name').textContent = name
  press('cast', key)
  el('files').replaceChildren()
  for (const [label, file] of [['GLB · 27 + 10', key+'.glb'], ['VRM', key+'.vrm'],
    ['Blender', key+'.blend'], ['High-poly', 'high-'+key+'.blend']]) {
    const link = document.createElement('a')
    link.textContent = label
    link.href = release + 'v13.3/mu13-' + file
    el('files').append(link)
  }
}

function clearAvatar(root) {
  const materials = new Set()
  const textures = new Set()
  const skeletons = new Set()
  root.traverse(child => {
    if (!child.isMesh) return
    child.geometry.dispose()
    materials.add(child.material)
    if (child.skeleton) skeletons.add(child.skeleton)
    if (child.material.map) textures.add(child.material.map)
  })
  for (const rig of skeletons) rig.dispose()
  for (const material of materials) material.dispose()
  for (const map of textures) {
    map.source.data.close?.()
    map.dispose()
  }
  root.removeFromParent()
}

function follow() {
  head.updateWorldMatrix(true, false)
  focus.set(0, height * .058, height * .019).applyMatrix4(head.matrixWorld)
  offset.subVectors(focus, controls.target)
  camera.position.add(offset)
  controls.target.copy(focus)
}

function frame(mode) {
  preset = mode
  close = mode === 'face' || mode === 'above'
  if (!model) return
  const dancing = ['Pirouette', 'PortDeBras', 'Charleston'].includes(selected)
  const airborne = ['Takeoff', 'Land', 'Hover', 'Jump', 'Fly'].includes(selected)
  const wide = ['firefly', 'heavy'].includes(document.body.dataset.actor)
  const span = close ? .31 : airborne ? 1.76 : dancing ? 1.48 : 1.36
  const fit = Math.min(1, camera.aspect / (close ? .90 : dancing ? 1 : wide ? .83 : .71))
  const distance = height * span / (2 * Math.tan(camera.fov * Math.PI / 360) * fit)
  if (close) follow()
  else controls.target.set(0, height * (airborne ? .69 : dancing ? .53 : .49), 0)
  camera.position.copy(controls.target)
  camera.position.z += mode === 'rear' ? -distance : distance
  if (mode === 'above') {
    offset.subVectors(camera.position, controls.target)
    offset.applyAxisAngle(new THREE.Vector3(1, 0, 0), -Math.PI / 4)
    offset.applyAxisAngle(normal, Math.PI / 9)
    camera.position.copy(controls.target).add(offset)
  }
  controls.update()
  el('view').setAttribute('aria-pressed', String(mode === 'face'))
  el('above').setAttribute('aria-pressed', String(mode === 'above'))
  el('rear').setAttribute('aria-pressed', String(mode === 'rear'))
  el('reset').setAttribute('aria-pressed', String(mode === 'body'))
}

function resize() {
  const {clientWidth: w, clientHeight: h} = canvas
  renderer.setSize(w, h, false)
  camera.aspect = w / h
  camera.updateProjectionMatrix()
  frame(preset || 'body')
}

function showTime() {
  time.value = animation.time
  el('count').textContent = animation.time.toFixed(1) + ' s'
}

async function fillLibrary(mesh, key, signal) {
  const response = await fetch(new URL('./' + key + '.motion?v=13.3', import.meta.url), { signal })
  if (!response.ok) throw new Error('HTTP ' + response.status)
  const raw = await new Response(response.body.pipeThrough(new DecompressionStream('deflate'))).arrayBuffer()
  const size = new DataView(raw).getUint32(0, true)
  const metadata = JSON.parse(new TextDecoder().decode(new Uint8Array(raw, 4, size)))
  const data = new Float32Array(raw, 4 + size)
  const names = new Map()
  mesh.traverse(obj => { if (obj.userData.name) names.set(obj.userData.name, obj.name) })
  const types = {
    rotation: ['quaternion', THREE.QuaternionKeyframeTrack],
    translation: ['position', THREE.VectorKeyframeTrack],
    scale: ['scale', THREE.VectorKeyframeTrack],
    weights: ['morphTargetInfluences', THREE.NumberKeyframeTrack]
  }
  for (const [title, [timing, tracks]] of Object.entries(metadata)) {
    const times = data.subarray(...timing)
    const endpoints = Float32Array.of(times[0], times.at(-1))
    const result = tracks.map(([node, kind, a, b, fixed]) => {
      const [property, Track] = types[kind]
      return new Track(names.get(node) + '.' + property, fixed ? endpoints : times, data.subarray(a,b))
    })
    mesh.animations.push(new THREE.AnimationClip(title, -1, result))
  }
}

let importing
async function motion(key) {
  selected = key
  press('moves', key)
  el('more').value = library.some(item => item[0] === key) ? key : ''
  const cmu = ['StudioWalk', 'Pirouette', 'PortDeBras', 'Charleston'].includes(key)
  el('credit').textContent = cmu ? 'CMU Graphics Lab  ·  Motion capture' : 'Multiple Universe  ·  Character animation'
  if (!model) return
  if (!model.animations.some(clip => clip.name === key)) {
    const source = model
    el('credit').textContent = 'Loading motion library…'
    try {
      importing ??= fillLibrary(model, document.body.dataset.actor, request.signal)
      await importing
    } catch (error) {
      if (source !== model) return
      importing = null
      if (key !== selected) return
      console.error(error)
      await motion(animation?.getClip().name || 'Idle')
      el('credit').textContent = 'Could not load this motion. Select it again to retry.'
      el('more').value = ''
      return
    }
    if (source !== model || key !== selected) return
    el('credit').textContent = 'Multiple Universe  ·  Character animation'
  }
  mixer.stopAllAction()
  const clip = THREE.AnimationClip.findByName(model.animations, key)
  servo = wings.map(bone => {
    const sample = prop => clip.tracks.find(t => t.name === bone.name + '.' + prop).createInterpolant()
    return {bone, scale: sample('scale'), orientation: sample('quaternion')}
  })
  animation = mixer.clipAction(clip).reset().play()
  mixer.update(0)
  document.body.dataset.motion = key
  if (location.protocol !== 'file:') {
    const url = new URL(location.href)
    url.searchParams.set('actor', document.body.dataset.actor)
    url.searchParams.set('motion', key)
    history.replaceState(null, '', url)
  }
  time.max = clip.duration
  showTime()
  frame(['Expression', 'Talk'].includes(key) || (expression !== 'auto' && (!preset || preset === 'face')) ? 'face' : ['rear','above'].includes(preset) ? preset : 'body')
}

function playback() {
  play.textContent = playing ? 'Pause' : 'Play'
  play.setAttribute('aria-label', playing ? 'Pause animation' : 'Play animation')
}

async function load(key) {
  mood.disabled = el('moodReset').disabled = true
  expressionValues = null
  if (request) request.abort()
  const pending = new AbortController()
  request = pending
  importing = null
  delete document.body.dataset.motion
  delete document.body.dataset.actor
  character(key)
  overlay('Loading ' + el('name').textContent + '…')
  play.disabled = time.disabled = true
  if (model) {
    mixer.stopAllAction()
    mixer.uncacheRoot(model)
    clearAvatar(model)
    model = mixer = head = animation = null
    renderer.clear()
  }
  try {
    const res = await fetch(new URL('./' + key + '.glb?v=13.3', import.meta.url), {signal: pending.signal})
    if (!res.ok) throw new Error('HTTP ' + res.status)
    const bytes = await res.arrayBuffer()
    if (pending.signal.aborted) return
    overlay('Preparing ' + el('name').textContent + '…')
    const gltf = await loader.parseAsync(bytes, '')
    if (pending.signal.aborted) {
      clearAvatar(gltf.scene)
      return
    }
    model = gltf.scene
    bindWings(model, gltf.parser.json.extras?.energyWings)
    model.animations = gltf.animations
    model.traverse(obj => {
      if (obj.isSkinnedMesh) obj.frustumCulled = false
    })
    scene.add(model)
    model.updateMatrixWorld(true)
    head = model.getObjectByName('Head')
    height = gltf.parser.json.extras?.height || head.getWorldPosition(focus).y / .856
    controls.minDistance = height * .19
    controls.maxDistance = height * 6
    mixer = new THREE.AnimationMixer(model)
    bindExpressions(gltf.parser.json.extras.expressionPresets)
    document.body.dataset.actor = key
    await motion(selected)
    if (pending.signal.aborted) return
    play.disabled = time.disabled = false
    overlay()
  } catch (e) {
    if (e.name === 'AbortError') return
    console.error(e)
    overlay('Preview unavailable. Select the character to retry or download the file.')
  }
}

function init() {
  mood.onchange = () => chooseExpression(mood.value, true)
  el('moodReset').onclick = () => chooseExpression('auto', false)
  buttons('cast', cast, load)
  buttons('moves', motions, motion)
  for (const [key, label] of library) el('more').add(new Option(label, key))
  el('more').onchange = e => motion(e.target.value || 'Idle')
  const param = new URLSearchParams(location.search)
  const key = cast.find(c => c[0] === param.get('actor'))?.[0] || 'mouse'
  character(key)
  motion([...motions, ...library].find(c => c[0] === param.get('motion'))?.[0] || 'Idle')
  try {
    renderer = new THREE.WebGLRenderer({canvas, alpha: true, antialias: true})
  } catch (error) {
    console.error(error)
    overlay('3D preview needs WebGL 2. Downloads and reference sheets are available below.')
    for (const button of el('cast').children) button.onclick = () => character(button.dataset.key)
    return
  }
  renderer.setPixelRatio(Math.min(devicePixelRatio, 2))
  controls = new OrbitControls(camera, canvas)
  controls.enablePan = false
  controls.maxPolarAngle = Math.PI * .75
  controls.minPolarAngle = .03
  new ResizeObserver(resize).observe(el('stage'))
  resize()
  el('reset').onclick = () => frame('body')
  el('view').onclick = () => frame('face')
  el('above').onclick = () => frame('above')
  el('rear').onclick = () => frame('rear')
  for (const control of el('wingModes').children) {
    control.onclick = () => changeWings(control.dataset.key)
  }
  play.onclick = () => { playing = !playing; playback() }
  time.oninput = () => {
    animation.time = Math.min(+time.value, +time.max - .00001)
    mixer.update(0)
    showTime()
  }
  playback()
  let last = performance.now()
  renderer.setAnimationLoop(now => {
    const dt = Math.min((now - last) / 1000, .1)
    last = now
    if (!model || !animation) return
    if (playing) {
      mixer.update(dt * Number(el('speed').value))
      showTime()
    }
    showWings(dt)
    if (close) follow()
    controls.update()
    // Keep the mixer's own values intact, including on paused and constant tracks.
    if (expressionValues) {
      faceSnapshot.set(face.morphTargetInfluences)
      for (const [i, value] of expressionValues.entries()) face.morphTargetInfluences[i] = value
    }
    renderer.render(scene, camera)
    if (expressionValues) {
      for (const [i, value] of faceSnapshot.entries()) face.morphTargetInfluences[i] = value
    }
  })
  load(key)
}
init()
