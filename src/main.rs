//! Forklift Pac — a forklift-themed Pac-Man for the Flipper Zero (128x64 mono).
//!
//! Theme: the maze is a warehouse, walls are racking/shelves, the player is a
//! forklift driver, the dots are pallets, the power pellets are energy drinks,
//! and the ghosts are safety inspectors (a Foreman who chases, an Apprentice who
//! tries to cut you off, and a Newbie who wanders).

#![no_std]
#![no_main]

extern crate alloc;
extern crate flipperzero_alloc;
extern crate flipperzero_rt;

use alloc::sync::Arc;
use core::ffi::CStr;
use core::time::Duration;

use flipperzero::furi::message_queue::MessageQueue;
use flipperzero::furi::sync::Mutex;
use flipperzero::furi::thread::sleep;
use flipperzero::gui::canvas::{Align, CanvasView, Font};
use flipperzero::gui::view_port::{ViewPort, ViewPortCallbacks};
use flipperzero::gui::Gui;
use flipperzero::input::{InputEvent, InputKey, InputType};
use flipperzero_rt::{entry, manifest};

manifest!(
    name = "Forklift Pac",
    app_version = 1,
    has_icon = false,
);
entry!(main);

// ============================================================================
// Map & rendering constants
// ============================================================================

const MAP_W: usize = 32;
const MAP_H: usize = 14;
const TILE: u8 = 4; //   4x4 px per cell -> 128x56 maze + 8px HUD

const HUD_Y: u8 = (MAP_H as u8) * TILE; // 56

// Game speeds (in ticks; one tick = TICK_MS).
const TICK_MS: u64 = 140;
const ENERGY_TICKS: u16 = 45;
const DEATH_TICKS: u16 = 8;
const WIN_HOLD_TICKS: u16 = 30;

// Scoring.
const PTS_PALLET: u32 = 10;
const PTS_ENERGY: u32 = 50;
const PTS_INSPECTOR: u32 = 200;

// Maze. `#` shelf, `.` pallet, `o` energy drink, ` ` open aisle.
// Each row must be exactly MAP_W bytes long.
#[rustfmt::skip]
const MAP_TEMPLATE: [&[u8; MAP_W]; MAP_H] = [
    b"################################",
    b"#o.............##.............o#",
    b"#.####.######..##..######.####.#",
    b"#..............................#",
    b"#.####.##.########.##.####.##..#",
    b"#......##....##....##..........#",
    b"######.##.##.##.##.##.##.#######",
    b"#......##....##....##..........#",
    b"######.##.##.##.##.##.##.#######",
    b"#......##....##....##..........#",
    b"#.####.##.########.##.####.##..#",
    b"#..............................#",
    b"#.####.######..##..######.####.#",
    b"#o.............##.............o#",
];

// Spawn points.
const PLAYER_SPAWN: (i8, i8) = (16, 11);
const INSPECTOR_SPAWNS: [(i8, i8); 3] = [(15, 7), (16, 7), (17, 7)];

// ============================================================================
// Game types
// ============================================================================

#[derive(Copy, Clone, PartialEq, Eq)]
enum Dir { Up, Down, Left, Right, None }

impl Dir {
    fn delta(self) -> (i8, i8) {
        match self {
            Dir::Up => (0, -1),
            Dir::Down => (0, 1),
            Dir::Left => (-1, 0),
            Dir::Right => (1, 0),
            Dir::None => (0, 0),
        }
    }
    fn opposite(self) -> Dir {
        match self {
            Dir::Up => Dir::Down,
            Dir::Down => Dir::Up,
            Dir::Left => Dir::Right,
            Dir::Right => Dir::Left,
            Dir::None => Dir::None,
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum InspectorMode { Patrol, Scared, Eyes }

#[derive(Copy, Clone)]
enum AiStyle { Chase, Ambush, Wander }

#[derive(Copy, Clone)]
struct Entity { x: i8, y: i8, dir: Dir }

#[derive(Copy, Clone)]
struct Inspector {
    e: Entity,
    home: (i8, i8),
    mode: InspectorMode,
    ai: AiStyle,
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Phase { Title, Playing, Death, GameOver, Won }

const N_INSPECTORS: usize = 3;

struct Game {
    map: [[u8; MAP_W]; MAP_H],
    player: Entity,
    next_dir: Dir,
    inspectors: [Inspector; N_INSPECTORS],
    score: u32,
    high_score: u32,
    lives: u8,
    pallets_left: u16,
    energy_timer: u16,
    eat_combo: u32,
    death_timer: u16,
    win_timer: u16,
    phase: Phase,
    tick: u32,
    rng: u32,
}

// ============================================================================
// Game logic
// ============================================================================

impl Game {
    fn new(high_score: u32) -> Self {
        let mut map = [[b' '; MAP_W]; MAP_H];
        let mut pallets = 0u16;
        for y in 0..MAP_H {
            let row = MAP_TEMPLATE[y];
            for x in 0..MAP_W {
                map[y][x] = row[x];
                if row[x] == b'.' || row[x] == b'o' {
                    pallets += 1;
                }
            }
        }

        // Clear pallets under spawn points so spawn isn't a free pickup loop.
        let mut clear = |map: &mut [[u8; MAP_W]; MAP_H], pallets: &mut u16, x: i8, y: i8| {
            if (0..MAP_W as i8).contains(&x) && (0..MAP_H as i8).contains(&y) {
                let c = &mut map[y as usize][x as usize];
                if *c == b'.' || *c == b'o' {
                    *c = b' ';
                    *pallets -= 1;
                }
            }
        };
        clear(&mut map, &mut pallets, PLAYER_SPAWN.0, PLAYER_SPAWN.1);
        for s in &INSPECTOR_SPAWNS {
            clear(&mut map, &mut pallets, s.0, s.1);
        }

        let ai = [AiStyle::Chase, AiStyle::Ambush, AiStyle::Wander];
        let mut inspectors = [Inspector {
            e: Entity { x: 0, y: 0, dir: Dir::Left },
            home: (0, 0),
            mode: InspectorMode::Patrol,
            ai: AiStyle::Chase,
        }; N_INSPECTORS];
        for i in 0..N_INSPECTORS {
            inspectors[i] = Inspector {
                e: Entity { x: INSPECTOR_SPAWNS[i].0, y: INSPECTOR_SPAWNS[i].1, dir: Dir::Left },
                home: INSPECTOR_SPAWNS[i],
                mode: InspectorMode::Patrol,
                ai: ai[i],
            };
        }

        Game {
            map,
            player: Entity { x: PLAYER_SPAWN.0, y: PLAYER_SPAWN.1, dir: Dir::Left },
            next_dir: Dir::Left,
            inspectors,
            score: 0,
            high_score,
            lives: 3,
            pallets_left: pallets,
            energy_timer: 0,
            eat_combo: 1,
            death_timer: 0,
            win_timer: 0,
            phase: Phase::Title,
            tick: 0,
            rng: 0xACE1_BEEF,
        }
    }

    fn reset_positions(&mut self) {
        self.player.x = PLAYER_SPAWN.0;
        self.player.y = PLAYER_SPAWN.1;
        self.player.dir = Dir::Left;
        self.next_dir = Dir::Left;
        for i in 0..N_INSPECTORS {
            self.inspectors[i].e.x = self.inspectors[i].home.0;
            self.inspectors[i].e.y = self.inspectors[i].home.1;
            self.inspectors[i].e.dir = Dir::Left;
            self.inspectors[i].mode = InspectorMode::Patrol;
        }
        self.energy_timer = 0;
        self.eat_combo = 1;
    }

    fn rng_next(&mut self) -> u32 {
        // xorshift32
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        if x == 0 { x = 0xDEAD_BEEF; }
        self.rng = x;
        x
    }

    fn tile_at(&self, x: i8, y: i8) -> u8 {
        if y < 0 || (y as usize) >= MAP_H {
            return b'#';
        }
        let xi = ((x as i32).rem_euclid(MAP_W as i32)) as usize;
        self.map[y as usize][xi]
    }

    fn is_open(&self, x: i8, y: i8) -> bool {
        self.tile_at(x, y) != b'#'
    }

    // ------------------------------------------------------------------
    // Per-tick updates
    // ------------------------------------------------------------------

    fn step_player(&mut self) {
        // Try queued direction first (Pacman-style turn buffering).
        let p = self.player;
        let try_dir = |g: &Game, e: Entity, d: Dir| -> Option<Entity> {
            let (dx, dy) = d.delta();
            let nx = e.x + dx;
            let ny = e.y + dy;
            if ny < 0 || (ny as usize) >= MAP_H { return None; }
            let wx = ((nx as i32).rem_euclid(MAP_W as i32)) as i8;
            if g.map[ny as usize][wx as usize] == b'#' { return None; }
            Some(Entity { x: wx, y: ny, dir: d })
        };

        if let Some(np) = try_dir(self, p, self.next_dir) {
            self.player = np;
        } else if let Some(np) = try_dir(self, p, p.dir) {
            self.player = np;
        }

        // Pickup
        let cell = &mut self.map[self.player.y as usize][self.player.x as usize];
        match *cell {
            b'.' => {
                *cell = b' ';
                self.score += PTS_PALLET;
                self.pallets_left -= 1;
            }
            b'o' => {
                *cell = b' ';
                self.score += PTS_ENERGY;
                self.pallets_left -= 1;
                self.energy_timer = ENERGY_TICKS;
                self.eat_combo = 1;
                for ins in &mut self.inspectors {
                    if ins.mode == InspectorMode::Patrol {
                        ins.mode = InspectorMode::Scared;
                        ins.e.dir = ins.e.dir.opposite();
                    }
                }
            }
            _ => {}
        }
    }

    fn step_inspector(&mut self, idx: usize) {
        let ins = self.inspectors[idx];

        // Eyes that reached home -> back into the fray.  If the player still
        // has the energy drink running, the inspector re-emerges as Scared
        // (still vulnerable) instead of going straight back to Patrol.
        if ins.mode == InspectorMode::Eyes
            && (ins.e.x, ins.e.y) == (ins.home.0, ins.home.1)
        {
            self.inspectors[idx].mode = if self.energy_timer > 0 {
                InspectorMode::Scared
            } else {
                InspectorMode::Patrol
            };
            return;
        }

        // Choose target tile.
        let target: (i32, i32) = match ins.mode {
            InspectorMode::Eyes => (ins.home.0 as i32, ins.home.1 as i32),
            InspectorMode::Scared => {
                // Random walk: pick a non-reverse legal direction.
                let order_start = (self.rng_next() % 4) as usize;
                let dirs = [Dir::Up, Dir::Right, Dir::Down, Dir::Left];
                for k in 0..4 {
                    let d = dirs[(order_start + k) % 4];
                    if d == ins.e.dir.opposite() { continue; }
                    let (dx, dy) = d.delta();
                    let nx = ins.e.x + dx;
                    let ny = ins.e.y + dy;
                    if self.is_open(nx, ny) {
                        let wx = ((nx as i32).rem_euclid(MAP_W as i32)) as i8;
                        self.inspectors[idx].e.x = wx;
                        self.inspectors[idx].e.y = ny;
                        self.inspectors[idx].e.dir = d;
                        return;
                    }
                }
                // Forced reverse if cornered.
                let d = ins.e.dir.opposite();
                let (dx, dy) = d.delta();
                let nx = ins.e.x + dx;
                let ny = ins.e.y + dy;
                if self.is_open(nx, ny) {
                    let wx = ((nx as i32).rem_euclid(MAP_W as i32)) as i8;
                    self.inspectors[idx].e.x = wx;
                    self.inspectors[idx].e.y = ny;
                    self.inspectors[idx].e.dir = d;
                }
                return;
            }
            InspectorMode::Patrol => match ins.ai {
                AiStyle::Chase => (self.player.x as i32, self.player.y as i32),
                AiStyle::Ambush => {
                    let (dx, dy) = self.player.dir.delta();
                    (
                        self.player.x as i32 + (dx as i32) * 4,
                        self.player.y as i32 + (dy as i32) * 4,
                    )
                }
                AiStyle::Wander => {
                    let dist_sq = {
                        let ddx = (ins.e.x as i32) - (self.player.x as i32);
                        let ddy = (ins.e.y as i32) - (self.player.y as i32);
                        ddx * ddx + ddy * ddy
                    };
                    if dist_sq < 36 {
                        // Run to lower-right corner when too close — classic Clyde.
                        (MAP_W as i32 - 1, MAP_H as i32 - 1)
                    } else {
                        (self.player.x as i32, self.player.y as i32)
                    }
                }
            },
        };

        // Greedy step: pick the legal non-reverse move that minimizes distance.
        // Tie-break order Up > Left > Down > Right matches classic Pac-Man.
        let dirs = [Dir::Up, Dir::Left, Dir::Down, Dir::Right];
        let mut best: Option<(i32, Dir, i8, i8)> = None;
        for &d in &dirs {
            if d == ins.e.dir.opposite() { continue; }
            let (dx, dy) = d.delta();
            let nx = ins.e.x + dx;
            let ny = ins.e.y + dy;
            if !self.is_open(nx, ny) { continue; }
            let wx = ((nx as i32).rem_euclid(MAP_W as i32)) as i8;
            let dxx = (wx as i32) - target.0;
            let dyy = (ny as i32) - target.1;
            let dist = dxx * dxx + dyy * dyy;
            if best.map_or(true, |(bd, _, _, _)| dist < bd) {
                best = Some((dist, d, wx, ny));
            }
        }
        if let Some((_, d, nx, ny)) = best {
            self.inspectors[idx].e.x = nx;
            self.inspectors[idx].e.y = ny;
            self.inspectors[idx].e.dir = d;
        } else {
            // Dead end — reverse.
            let d = ins.e.dir.opposite();
            let (dx, dy) = d.delta();
            let nx = ins.e.x + dx;
            let ny = ins.e.y + dy;
            if self.is_open(nx, ny) {
                let wx = ((nx as i32).rem_euclid(MAP_W as i32)) as i8;
                self.inspectors[idx].e.x = wx;
                self.inspectors[idx].e.y = ny;
                self.inspectors[idx].e.dir = d;
            }
        }
    }

    fn check_collisions(&mut self) {
        for i in 0..N_INSPECTORS {
            let ins = self.inspectors[i];
            if ins.e.x == self.player.x && ins.e.y == self.player.y {
                match ins.mode {
                    InspectorMode::Patrol => {
                        // Crash! Lose a life.
                        if self.lives <= 1 {
                            self.lives = 0;
                            self.phase = Phase::GameOver;
                        } else {
                            self.lives -= 1;
                            self.phase = Phase::Death;
                            self.death_timer = DEATH_TICKS;
                        }
                        return;
                    }
                    InspectorMode::Scared => {
                        self.score += PTS_INSPECTOR * self.eat_combo;
                        self.eat_combo = (self.eat_combo * 2).min(8);
                        self.inspectors[i].mode = InspectorMode::Eyes;
                    }
                    InspectorMode::Eyes => {}
                }
            }
        }
    }

    fn update(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        match self.phase {
            Phase::Title => {}
            Phase::Playing => {
                self.step_player();
                self.check_collisions();
                if self.phase != Phase::Playing { return; }

                if self.pallets_left == 0 {
                    self.phase = Phase::Won;
                    self.win_timer = WIN_HOLD_TICKS;
                    if self.score > self.high_score {
                        self.high_score = self.score;
                    }
                    return;
                }

                // Inspectors: Scared moves every other tick, Eyes every tick.
                let move_scared = (self.tick & 1) == 0;
                for i in 0..N_INSPECTORS {
                    let mode = self.inspectors[i].mode;
                    if mode == InspectorMode::Scared && !move_scared {
                        continue;
                    }
                    self.step_inspector(i);
                }
                self.check_collisions();

                if self.energy_timer > 0 {
                    self.energy_timer -= 1;
                    if self.energy_timer == 0 {
                        for ins in &mut self.inspectors {
                            if ins.mode == InspectorMode::Scared {
                                ins.mode = InspectorMode::Patrol;
                            }
                        }
                        self.eat_combo = 1;
                    }
                }
            }
            Phase::Death => {
                if self.death_timer > 0 {
                    self.death_timer -= 1;
                } else {
                    self.reset_positions();
                    self.phase = Phase::Playing;
                }
            }
            Phase::Won => {
                if self.win_timer > 0 {
                    self.win_timer -= 1;
                }
            }
            Phase::GameOver => {
                if self.score > self.high_score {
                    self.high_score = self.score;
                }
            }
        }
    }

    fn handle_input(&mut self, input: InputEvent) -> bool {
        // Returns true if app should exit.
        let pressed = matches!(input.type_, InputType::Press | InputType::Repeat);
        let short = input.type_ == InputType::Short;

        if input.key == InputKey::Back && short {
            return true;
        }

        match self.phase {
            Phase::Title => {
                if input.key == InputKey::Ok && short {
                    self.phase = Phase::Playing;
                }
            }
            Phase::Playing | Phase::Death => {
                if pressed {
                    match input.key {
                        InputKey::Up => self.next_dir = Dir::Up,
                        InputKey::Down => self.next_dir = Dir::Down,
                        InputKey::Left => self.next_dir = Dir::Left,
                        InputKey::Right => self.next_dir = Dir::Right,
                        _ => {}
                    }
                }
            }
            Phase::GameOver | Phase::Won => {
                if input.key == InputKey::Ok && short {
                    let hs = self.high_score;
                    *self = Game::new(hs);
                    self.phase = Phase::Playing;
                }
            }
        }
        false
    }

    // ------------------------------------------------------------------
    // Rendering
    // ------------------------------------------------------------------

    fn draw(&self, c: &mut CanvasView) {
        c.clear();

        // Maze
        for y in 0..MAP_H {
            for x in 0..MAP_W {
                let px = (x as u8) * TILE;
                let py = (y as u8) * TILE;
                match self.map[y][x] {
                    b'#' => {
                        // Shelf: filled block with a single-pixel highlight to read
                        // as "racking" instead of a solid wall.
                        c.draw_box(px, py, TILE, TILE);
                    }
                    b'.' => {
                        // Pallet: single pixel in the centre of the cell.
                        c.draw_dot(px + 1, py + 2);
                        c.draw_dot(px + 2, py + 2);
                    }
                    b'o' => {
                        // Energy drink: 2x2 pip.
                        c.draw_box(px + 1, py + 1, 2, 2);
                    }
                    _ => {}
                }
            }
        }

        // Inspectors below the player so the player is always visible.
        for ins in &self.inspectors {
            draw_inspector(c, ins, self.energy_timer, self.tick);
        }

        // Player — hide during the death-blink intervals so it reads as a hit.
        let blink = self.phase == Phase::Death && (self.tick & 1) == 0;
        if !blink {
            draw_forklift(c, &self.player);
        }

        // HUD bar
        draw_hud(c, self);

        // Overlays
        match self.phase {
            Phase::Title => draw_title(c, self.high_score),
            Phase::GameOver => draw_centred_banner(c, c"SHIFT OVER", c"OK to restart"),
            Phase::Won => draw_centred_banner(c, c"WAREHOUSE CLEAR!", c"OK for next shift"),
            _ => {}
        }
    }
}

// ============================================================================
// Sprite drawing
// ============================================================================

fn draw_forklift(c: &mut CanvasView, e: &Entity) {
    let px = (e.x as u8) * TILE;
    let py = (e.y as u8) * TILE;
    // Body
    c.draw_box(px, py, TILE, TILE);
    // Headlight: one inverted pixel pointing in the facing direction.
    let (lx, ly) = match e.dir {
        Dir::Up => (px + 1, py),
        Dir::Down => (px + 2, py + 3),
        Dir::Left => (px, py + 2),
        Dir::Right => (px + 3, py + 1),
        Dir::None => (px + 1, py + 1),
    };
    // "Knock out" the headlight pixel so it shows white-on-black.
    c.invert_color();
    c.draw_dot(lx, ly);
    c.invert_color();
}

fn draw_inspector(c: &mut CanvasView, ins: &Inspector, energy_timer: u16, tick: u32) {
    let px = (ins.e.x as u8) * TILE;
    let py = (ins.e.y as u8) * TILE;
    match ins.mode {
        InspectorMode::Patrol => {
            // Hard hat: solid body + dotted top row.
            c.draw_box(px, py + 1, TILE, TILE - 1);
            c.draw_dot(px + 1, py);
            c.draw_dot(px + 2, py);
        }
        InspectorMode::Scared => {
            // Blink for the final few ticks of the energy mode.
            let about_to_recover = energy_timer < 10 && (tick & 1) == 0;
            if about_to_recover {
                c.draw_box(px, py + 1, TILE, TILE - 1);
                c.draw_dot(px + 1, py);
                c.draw_dot(px + 2, py);
            } else {
                // Outline only — looks vulnerable, easy to distinguish.
                c.draw_frame(px, py, TILE, TILE);
                c.draw_dot(px + 1, py + 2);
                c.draw_dot(px + 2, py + 2);
            }
        }
        InspectorMode::Eyes => {
            // Just two pixels representing eyes heading home.
            c.draw_dot(px + 1, py + 1);
            c.draw_dot(px + 2, py + 1);
        }
    }
}

// ============================================================================
// HUD & overlays
// ============================================================================

fn draw_hud(c: &mut CanvasView, g: &Game) {
    // Separator line
    for x in 0..128u8 {
        c.draw_dot(x, HUD_Y);
    }

    c.set_font(Font::Secondary);

    // Score on the left
    let mut sbuf = [0u8; 16];
    let s = fmt_label_u32(b"S:", g.score, &mut sbuf);
    c.draw_str(1, HUD_Y + 7, s);

    // High score in the middle
    let mut hbuf = [0u8; 16];
    let h = fmt_label_u32(b"H:", g.high_score, &mut hbuf);
    c.draw_str(46, HUD_Y + 7, h);

    // Lives on the right as little forklift glyphs.
    let mut lx = 128u8 - 1 - 4;
    for _ in 0..g.lives {
        c.draw_box(lx, HUD_Y + 2, 4, 4);
        lx = lx.saturating_sub(5);
    }
}

fn draw_title(c: &mut CanvasView, high_score: u32) {
    // Dim background by drawing a frame the screen.
    c.invert_color();
    c.draw_box(8, 12, 128 - 16, 40);
    c.invert_color();
    c.draw_frame(8, 12, 128 - 16, 40);

    c.set_font(Font::Primary);
    c.draw_str_aligned(c"FORKLIFT PAC", 64, 22, Align::Center, Align::Center);

    c.set_font(Font::Secondary);
    c.draw_str_aligned(c"OK to start shift", 64, 36, Align::Center, Align::Center);

    let mut buf = [0u8; 16];
    let s = fmt_label_u32(b"High: ", high_score, &mut buf);
    c.draw_str_aligned(s, 64, 46, Align::Center, Align::Center);
}

fn draw_centred_banner(c: &mut CanvasView, top: &CStr, bottom: &CStr) {
    c.invert_color();
    c.draw_box(6, 18, 128 - 12, 22);
    c.invert_color();
    c.draw_frame(6, 18, 128 - 12, 22);

    c.set_font(Font::Primary);
    c.draw_str_aligned(top, 64, 27, Align::Center, Align::Center);
    c.set_font(Font::Secondary);
    c.draw_str_aligned(bottom, 64, 36, Align::Center, Align::Center);
}

// ============================================================================
// String formatting (no_std)
// ============================================================================

fn fmt_label_u32<'a>(label: &[u8], n: u32, buf: &'a mut [u8; 16]) -> &'a CStr {
    // Layout: [label bytes][digits][NUL]. We write from the end forward.
    let mut idx = buf.len() - 1;
    buf[idx] = 0;
    if n == 0 {
        idx -= 1;
        buf[idx] = b'0';
    } else {
        let mut n = n;
        while n > 0 {
            idx -= 1;
            buf[idx] = b'0' + (n % 10) as u8;
            n /= 10;
        }
    }
    // Prepend label.
    let mut li = label.len();
    while li > 0 {
        li -= 1;
        idx -= 1;
        buf[idx] = label[li];
    }
    // SAFETY: we wrote ASCII bytes and a trailing NUL, with no interior NULs.
    unsafe { CStr::from_bytes_with_nul_unchecked(&buf[idx..]) }
}

// ============================================================================
// View-port glue
// ============================================================================

enum AppEvent {
    Input(InputEvent),
    Tick,
}

struct UiHooks {
    state: Arc<Mutex<Game>>,
    queue: Arc<MessageQueue<AppEvent>>,
}

impl ViewPortCallbacks for UiHooks {
    fn on_draw(&mut self, mut canvas: CanvasView) {
        let game = self.state.lock();
        game.draw(&mut canvas);
    }
    fn on_input(&mut self, event: InputEvent) {
        let _ = self.queue.put(AppEvent::Input(event), Duration::MAX);
    }
}

// ============================================================================
// Entry point
// ============================================================================

fn main(_args: Option<&CStr>) -> i32 {
    let game = Arc::new(Mutex::new(Game::new(0)));
    let queue: Arc<MessageQueue<AppEvent>> = Arc::new(MessageQueue::new(16));

    let hooks = UiHooks {
        state: game.clone(),
        queue: queue.clone(),
    };
    let mut view_port = ViewPort::new(hooks);

    let mut gui = Gui::new();
    gui.add_view_port(&mut view_port, flipperzero::gui::GuiLayer::Fullscreen);

    // Main loop: drive ticks ourselves by treating queue timeout as a tick.
    let tick = Duration::from_millis(TICK_MS);
    'app: loop {
        match queue.get(tick) {
            Ok(AppEvent::Input(input)) => {
                let mut g = game.lock();
                if g.handle_input(input) {
                    break 'app;
                }
            }
            Ok(AppEvent::Tick) => {
                let mut g = game.lock();
                g.update();
            }
            Err(_) => {
                // Timeout -> game tick.
                let mut g = game.lock();
                g.update();
            }
        }
        // Ask the GUI service to redraw.
        view_port.update();
    }

    // Tear down so the GUI thread stops calling back into freed state.
    view_port.set_enabled(false);
    drop(view_port);

    // Brief settle so any in-flight callback can finish.
    sleep(Duration::from_millis(20));
    0
}
