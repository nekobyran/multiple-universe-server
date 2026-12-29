import * as THREE from 'three'
import { OrbitControls } from './lib/OrbitControls.js'
import { GLTFLoader } from './lib/GLTFLoader.js'

const cast = [
  ['rookie', 'Rookie', '萌新'],
  ['phantom', 'Phantom', '幻灵'],
  ['nightingale', 'Nightingale', '夜莺'],
  ['wind', 'Wind', '风声'],
  ['web', 'Web', '网虫']
]
const motions = [
  ['Idle', 'Idle'], ['StudioWalk', 'Studio walk'], ['Pirouette', 'Pirouette'],
  ['PortDeBras', 'Port de bras'], ['Charleston', 'Charleston'],
  ['Walk', 'Walk'], ['Run', 'Run'], ['Expression', 'Expressions']
]
const release = 'https://github.com/nekobyran/multiple-universe-core-v7/releases/download/v13.0/'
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
  for (const [label, file] of [['GLB · 27 clips', key+'.glb'], ['VRM', key+'.vrm'],
    ['Blender', key+'.blend'], ['High-poly', 'high-'+key+'.blend']]) {
    const link = document.createElement('a')
    link.textContent = label
    link.href = release + 'mu13-' + file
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
  close = mode !== 'body'
  if (!model) return
  const dancing = ['Pirouette', 'PortDeBras', 'Charleston'].includes(selected)
  const span = close ? .27 : dancing ? 1.46 : 1.36
  const fit = Math.min(1, camera.aspect / (close ? .98 : dancing ? 1 : .66))
  const distance = height * span / (2 * Math.tan(camera.fov * Math.PI / 360) * fit)
  if (close) follow()
  else controls.target.set(0, height * (dancing ? .53 : .49), 0)
  camera.position.copy(controls.target)
  camera.position.z += distance
  if (mode === 'above') {
    offset.subVectors(camera.position, controls.target)
    offset.applyAxisAngle(new THREE.Vector3(1, 0, 0), -Math.PI / 4)
    offset.applyAxisAngle(normal, Math.PI / 9)
    camera.position.copy(controls.target).add(offset)
  }
  controls.update()
  el('view').setAttribute('aria-pressed', String(mode === 'face'))
  el('above').setAttribute('aria-pressed', String(mode === 'above'))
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

function motion(key) {
  selected = key
  press('moves', key)
  const cmu = ['StudioWalk', 'Pirouette', 'PortDeBras', 'Charleston'].includes(key)
  el('credit').textContent = cmu ? 'CMU Graphics Lab  ·  Motion capture' : 'Multiple Universe  ·  Character animation'
  if (!model) return
  mixer.stopAllAction()
  const clip = THREE.AnimationClip.findByName(model.animations, key)
  animation = mixer.clipAction(clip).reset().play()
  mixer.update(0)
  time.max = clip.duration
  showTime()
  frame(key === 'Expression' ? 'face' : preset === 'above' ? 'above' : 'body')
}

function playback() {
  play.textContent = playing ? 'Pause' : 'Play'
  play.setAttribute('aria-label', playing ? 'Pause animation' : 'Play animation')
}

async function load(key) {
  if (request) request.abort()
  const pending = new AbortController()
  request = pending
  character(key)
  overlay('Loading ' + el('name').textContent + '…')
  play.disabled = time.disabled = true
  if (model) {
    mixer.stopAllAction()
    mixer.uncacheRoot(model)
    clearAvatar(model)
    model = mixer = head = animation = null
  }
  try {
    const res = await fetch(new URL('./' + key + '.glb', import.meta.url), {signal: pending.signal})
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
    model.animations = gltf.animations
    model.traverse(obj => {
      if (obj.isSkinnedMesh) obj.frustumCulled = false
    })
    scene.add(model)
    model.updateMatrixWorld(true)
    head = model.getObjectByName('Head')
    height = head.getWorldPosition(focus).y / .856
    controls.minDistance = height * .19
    controls.maxDistance = height * 6
    mixer = new THREE.AnimationMixer(model)
    motion(selected)
    play.disabled = time.disabled = false
    overlay()
    document.body.dataset.actor = key
  } catch (e) {
    if (e.name === 'AbortError') return
    console.error(e)
    overlay('Preview unavailable. Select the character to retry or download the file.')
  }
}

function init() {
  buttons('cast', cast, load)
  buttons('moves', motions, motion)
  const param = new URLSearchParams(location.search)
  const key = cast.find(c => c[0] === param.get('actor'))?.[0] || cast[0][0]
  character(key)
  motion(motions.find(c => c[0] === param.get('motion'))?.[0] || 'Idle')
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
    if (close) follow()
    controls.update()
    renderer.render(scene, camera)
  })
  load(key)
}
init()
