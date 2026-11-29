// This is derived from `ratatui::Terminal`, which is licensed under the following terms:
//
// The MIT License (MIT)
// Copyright (c) 2016-2022 Florian Dehau
// Copyright (c) 2023-2025 The Ratatui Developers
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
use std::io;
use std::io::Write;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use crossterm::cursor::MoveTo;
use crossterm::cursor::RestorePosition;
use crossterm::cursor::SavePosition;
use crossterm::cursor::SetCursorStyle;
use crossterm::queue;
use crossterm::style::Colored;
use crossterm::style::Colors;
use crossterm::style::Print;
use crossterm::style::SetAttribute;
use crossterm::style::SetBackgroundColor;
use crossterm::style::SetColors;
use crossterm::style::SetForegroundColor;
use crossterm::terminal::Clear;
use derive_more::IsVariant;
use ratatui::backend::Backend;
use ratatui::backend::ClearType;
use ratatui::backend::IntoCrossterm;
use ratatui::buffer::Buffer;
use ratatui::buffer::CellDiffOption;
use ratatui::buffer::CellWidth;
use ratatui::layout::Position;
use ratatui::layout::Rect;
use ratatui::layout::Size;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::widgets::WidgetRef;

mod cursor;

// Panic and handoff cleanup cannot access the Terminal. Only the stdout TUI sets this flag.
pub(crate) static STDOUT_CURSOR_STYLED: AtomicBool = AtomicBool::new(false);

#[cfg(test)]
#[path = "custom_terminal_test_support.rs"]
pub(crate) mod test_support;

pub(crate) fn osc8_hyperlink_parts(symbol: &str) -> Option<(&str, &str)> {
    let content = symbol.strip_prefix("\x1b]8;;")?;
    let destination_end = content.find('\x07')?;
    let destination = &content[..destination_end];
    if destination.is_empty() {
        return None;
    }
    let visible = content[destination_end + 1..].strip_suffix("\x1b]8;;\x07")?;
    Some((destination, visible))
}

pub struct Frame<'a> {
    /// Where should the cursor be after drawing this frame?
    ///
    /// If `None`, the cursor is hidden and its position is controlled by the backend. If `Some((x,
    /// y))`, the cursor is shown and placed at `(x, y)` after the call to `Terminal::draw()`.
    pub(crate) cursor_position: Option<Position>,

    /// Visible cursor shape to apply after drawing this frame.
    cursor_style: SetCursorStyle,

    /// The area of the viewport
    pub(crate) viewport_area: Rect,

    /// The buffer that is used to draw the current frame
    pub(crate) buffer: &'a mut Buffer,

    /// Frame graphics to send after text, before the synchronized frame is committed.
    pub(crate) image_placements: Vec<crate::transcript_image::ImagePlacement>,
}

impl Frame<'_> {
    /// The area of the current frame
    ///
    /// This is guaranteed not to change during rendering, so may be called multiple times.
    ///
    /// If your app listens for a resize event from the backend, it should ignore the values from
    /// the event for any calculations that are used to render the current frame and use this value
    /// instead as this is the area of the buffer that is used to render the current frame.
    pub const fn area(&self) -> Rect {
        self.viewport_area
    }

    /// Render a [`WidgetRef`] to the current buffer using [`WidgetRef::render_ref`].
    ///
    /// Usually the area argument is the size of the current frame or a sub-area of the current
    /// frame (which can be obtained using [`Layout`] to split the total area).
    #[allow(clippy::needless_pass_by_value)]
    pub fn render_widget_ref<W: WidgetRef>(&mut self, widget: W, area: Rect) {
        widget.render_ref(area, self.buffer);
    }

    /// After drawing this frame, make the cursor visible and put it at the specified (x, y)
    /// coordinates. If this method is not called, the cursor will be hidden.
    ///
    /// Note that this will interfere with calls to [`Terminal::hide_cursor`],
    /// [`Terminal::show_cursor`], and [`Terminal::set_cursor_position`]. Pick one of the APIs and
    /// stick with it.
    ///
    /// [`Terminal::hide_cursor`]: crate::Terminal::hide_cursor
    /// [`Terminal::show_cursor`]: crate::Terminal::show_cursor
    /// [`Terminal::set_cursor_position`]: crate::Terminal::set_cursor_position
    pub fn set_cursor_position<P: Into<Position>>(&mut self, position: P) {
        self.cursor_position = Some(position.into());
    }

    /// After drawing this frame, set the terminal's visible cursor style.
    pub fn set_cursor_style(&mut self, style: SetCursorStyle) {
        self.cursor_style = style;
    }

    /// Gets the buffer that this `Frame` draws into as a mutable reference.
    pub fn buffer_mut(&mut self) -> &mut Buffer {
        self.buffer
    }
}

#[derive(Debug, Default, Clone, Eq, PartialEq, Hash)]
pub struct Terminal<B>
where
    B: Backend<Error = io::Error> + Write,
{
    /// The backend used to interface with the terminal
    backend: B,
    pub(crate) virtual_image_base: Option<u32>,
    pub(crate) bidi_layout: bool,
    /// Holds the results of the current and previous draw calls. The two are compared at the end
    /// of each draw pass to output the necessary updates to the terminal
    buffers: [Buffer; 2],
    /// Index of the current buffer in the previous array
    current: usize,
    /// Whether the cursor is currently hidden
    pub hidden_cursor: bool,
    /// Last cursor style sent successfully, so ordinary redraws do not repaint its repair anchor.
    last_cursor_style: Option<SetCursorStyle>,
    /// Once we set a shape, keep the existing reset behavior even across cache invalidation.
    cursor_style_changed: bool,
    pub(crate) tracks_stdout_cursor: bool,
    /// Area of the viewport
    pub viewport_area: Rect,
    /// Last known size of the terminal. Used to detect if the internal buffers have to be resized.
    pub last_known_screen_size: Size,
    /// Last known position of the cursor. Used to find the new area when the viewport is inlined
    /// and the terminal resized.
    pub last_known_cursor_pos: Position,
    /// Count of visible history rows rendered above the viewport in inline mode.
    visible_history_rows: u16,
    #[cfg(test)]
    screen_size_override: Option<Size>,
}

impl<B> Drop for Terminal<B>
where
    B: Backend<Error = io::Error>,
    B: Write,
{
    fn drop(&mut self) {
        // Attempt to restore the cursor state
        if self.cursor_style_changed
            && let Err(err) = self.reset_cursor_style()
        {
            let _ = writeln!(
                io::stderr().lock(),
                "Failed to reset the cursor style: {err}"
            );
        }

        if self.hidden_cursor
            && let Err(err) = self.show_cursor()
        {
            let _ = writeln!(io::stderr().lock(), "Failed to show the cursor: {err}");
        }
    }
}

impl<B> Terminal<B>
where
    B: Backend<Error = io::Error>,
    B: Write,
{
    /// Creates a new [`Terminal`] with the given [`Backend`] and [`TerminalOptions`].
    pub fn with_options(mut backend: B) -> io::Result<Self> {
        let screen_size = backend.size()?;
        let cursor_pos = backend.get_cursor_position().unwrap_or_else(|err| {
            // Some PTYs do not answer CPR (`ESC[6n`); continue with a safe default instead
            // of failing TUI startup.
            tracing::warn!("failed to read initial cursor position; defaulting to origin: {err}");
            Position { x: 0, y: 0 }
        });
        Ok(Self::with_screen_size_and_cursor_position(
            backend,
            screen_size,
            cursor_pos,
        ))
    }

    /// Creates a new [`Terminal`] from a caller-provided initial cursor position.
    ///
    /// Startup code uses this when cursor probing has already happened outside the backend, for
    /// example through a bounded terminal probe. Supplying a stale or synthetic position changes
    /// the inline viewport anchor, so callers should only use this after they have chosen the same
    /// fallback they want the first render to honor.
    pub fn with_options_and_cursor_position(backend: B, cursor_pos: Position) -> io::Result<Self> {
        let screen_size = backend.size()?;
        Ok(Self::with_screen_size_and_cursor_position(
            backend,
            screen_size,
            cursor_pos,
        ))
    }

    fn with_screen_size_and_cursor_position(
        backend: B,
        screen_size: Size,
        cursor_pos: Position,
    ) -> Self {
        Self {
            backend,
            virtual_image_base: None,
            bidi_layout: false,
            buffers: [Buffer::empty(Rect::ZERO), Buffer::empty(Rect::ZERO)],
            current: 0,
            hidden_cursor: false,
            last_cursor_style: None,
            cursor_style_changed: false,
            tracks_stdout_cursor: false,
            viewport_area: Rect::new(
                /*x*/ 0,
                cursor_pos.y,
                /*width*/ 0,
                /*height*/ 0,
            ),
            last_known_screen_size: screen_size,
            last_known_cursor_pos: cursor_pos,
            visible_history_rows: 0,
            #[cfg(test)]
            screen_size_override: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_screen_size_and_cursor_position_for_test(
        backend: B,
        screen_size: Size,
        cursor_pos: Position,
    ) -> Self {
        let mut terminal =
            Self::with_screen_size_and_cursor_position(backend, screen_size, cursor_pos);
        terminal.screen_size_override = Some(screen_size);
        terminal
    }

    /// Get a Frame object which provides a consistent view into the terminal state for rendering.
    pub fn get_frame(&mut self) -> Frame<'_> {
        Frame {
            image_placements: Vec::new(),
            cursor_position: None,
            cursor_style: SetCursorStyle::DefaultUserShape,
            viewport_area: self.viewport_area,
            buffer: self.current_buffer_mut(),
        }
    }

    /// Gets the current buffer as a reference.
    fn current_buffer(&self) -> &Buffer {
        &self.buffers[self.current]
    }

    /// Gets the current buffer as a mutable reference.
    fn current_buffer_mut(&mut self) -> &mut Buffer {
        &mut self.buffers[self.current]
    }

    /// Gets the previous buffer as a reference.
    pub(crate) fn previous_buffer(&self) -> &Buffer {
        &self.buffers[1 - self.current]
    }

    /// Gets the previous buffer as a mutable reference.
    fn previous_buffer_mut(&mut self) -> &mut Buffer {
        &mut self.buffers[1 - self.current]
    }

    /// Gets the backend
    pub const fn backend(&self) -> &B {
        &self.backend
    }

    /// Gets the backend as a mutable reference
    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    /// Obtains a difference between the previous and the current buffer and passes it to the
    /// current backend for drawing.
    pub fn flush(&mut self) -> io::Result<()> {
        let updates = diff_buffers(self.previous_buffer(), self.current_buffer());
        self.flush_updates(updates)
    }

    fn flush_updates(&mut self, updates: Vec<DrawCommand>) -> io::Result<()> {
        let last_put_command = updates.iter().rfind(|command| command.is_put());
        if let Some(&DrawCommand::Put { x, y, .. }) = last_put_command {
            self.last_known_cursor_pos = Position { x, y };
        }
        draw(&mut self.backend, updates.into_iter())
    }

    /// Updates the Terminal so that internal buffers match the requested area.
    ///
    /// Requested area will be saved to remain consistent when rendering. This leads to a full clear
    /// of the screen.
    pub fn resize(&mut self, screen_size: Size) -> io::Result<()> {
        self.last_known_screen_size = screen_size;
        Ok(())
    }

    /// Sets the viewport area.
    pub fn set_viewport_area(&mut self, area: Rect) {
        if self.viewport_area != area {
            self.invalidate_cursor_state();
        }
        self.current_buffer_mut().resize(area);
        self.previous_buffer_mut().resize(area);
        self.viewport_area = area;
        self.visible_history_rows = self.visible_history_rows.min(area.top());
    }

    /// Draws a single frame to the terminal.
    /// Applications should call `draw` in a loop to continuously render the terminal.
    ///
    /// This method will:
    ///
    /// - autoresize the terminal if necessary
    /// - call the render callback, passing it a [`Frame`] reference to render to
    /// - flush the current internal state by copying the current buffer to the backend
    /// - move the cursor to the last known position if it was set during the rendering closure
    ///
    /// The render callback should fully render the entire frame when called, including areas that
    /// are unchanged from the previous frame. This is because each frame is compared to the
    /// previous frame to determine what has changed, and only the changes are written to the
    /// terminal. If the render callback does not fully render the frame, the terminal will not be
    /// in a consistent state.
    pub fn draw<F>(&mut self, render_callback: F) -> io::Result<()>
    where
        F: FnOnce(&mut Frame),
    {
        let screen_size = self.size()?;
        self.draw_with_size(screen_size, &mut Vec::new(), render_callback)
    }

    /// Remove graphics on the screen that owns them before switching buffers or yielding the terminal.
    pub(crate) fn clear_frame_images(
        &mut self,
        images: &mut Vec<crate::transcript_image::ImagePlacement>,
    ) -> io::Result<()> {
        if images.is_empty() {
            return Ok(());
        }
        let text = self.previous_buffer().clone();
        let cursor = (!self.hidden_cursor).then_some(self.last_known_cursor_pos);
        let style = self
            .last_cursor_style
            .unwrap_or(SetCursorStyle::DefaultUserShape);
        self.draw_with_size(self.last_known_screen_size, images, |frame| {
            *frame.buffer = text;
            if let Some(cursor) = cursor {
                frame.set_cursor_position(cursor);
                frame.set_cursor_style(style);
            }
        })
    }

    /// Draws a single frame using a screen size already obtained by the caller.
    pub(crate) fn draw_with_size<F>(
        &mut self,
        screen_size: Size,
        retained_images: &mut Vec<crate::transcript_image::ImagePlacement>,
        render_callback: F,
    ) -> io::Result<()>
    where
        F: FnOnce(&mut Frame),
    {
        if screen_size != self.last_known_screen_size {
            self.resize(screen_size)?;
        }
        let mut frame = self.get_frame();

        render_callback(&mut frame);

        // We can't change the cursor position right away because we have to flush the frame to
        // stdout first. But we also can't keep the frame around, since it holds a &mut to
        // Buffer. Thus, we're taking the important data out of the Frame and dropping it.
        let cursor_position = frame.cursor_position;
        let cursor_style = frame.cursor_style;
        let mut images = std::mem::take(&mut frame.image_placements);
        let first_id = if let Some(base) = self.virtual_image_base {
            images.truncate(crate::pets::FIRST_PET_SLOT as usize);
            base
        } else {
            crate::transcript_image::FIRST_IMAGE_ID
        };
        let virtual_placements = self.virtual_image_base.is_some();
        // Virtual placements retain placeholder cells, so keep their existing positional IDs and redraw
        // behavior. Native Kitty can keep the same ID and pixels as other images change.
        if !virtual_placements || *retained_images == images {
            for image in &mut images {
                if let Some(index) = retained_images.iter().position(|old| old == image) {
                    *image = retained_images.swap_remove(index);
                }
            }
        } else if !retained_images.is_empty() {
            self.invalidate_viewport();
        }
        let mut moved = Vec::new();
        if !virtual_placements && crate::terminal_capabilities::images::retains_image_data() {
            for (index, image) in images.iter_mut().enumerate() {
                if image.terminal_id.is_none()
                    && image.image.protocol != crate::pets::ImageProtocol::Sixel
                    && let Some(previous) = retained_images.iter().position(|old| {
                        std::sync::Arc::ptr_eq(&old.image, &image.image)
                            && old.first_row == image.first_row
                            && old.area.as_size() == image.area.as_size()
                    })
                {
                    let mut old = retained_images.swap_remove(previous);
                    old.area = image.area;
                    *image = old;
                    moved.push(index);
                }
            }
        }
        for old in retained_images.drain(..) {
            match old.image.protocol {
                crate::pets::ImageProtocol::Kitty | crate::pets::ImageProtocol::KittyLocalFile => {
                    if let Some(id) = old.terminal_id {
                        self.backend
                            .write_all(crate::pets::kitty_delete_image(id).as_bytes())?;
                    }
                }
                crate::pets::ImageProtocol::Sixel => self.invalidate_viewport(),
            }
        }

        // A text clear, focus highlight, or full repaint can erase an otherwise stable image.
        let updates = diff_buffers(self.previous_buffer(), self.current_buffer());
        let mut redraw = Vec::new();
        let mut next_id = first_id;
        for index in 0..images.len() {
            let image = &images[index];
            if image.terminal_id.is_none() {
                while images
                    .iter()
                    .any(|other| other.terminal_id == Some(next_id))
                {
                    next_id += 1;
                }
                images[index].terminal_id = Some(next_id);
                redraw.push(index);
                next_id += 1;
            } else if !moved.contains(&index)
                && updates.iter().any(|update| match update {
                    DrawCommand::Put { x, y, .. } => image.area.contains((*x, *y).into()),
                    DrawCommand::ClearToEnd { x, y } => {
                        (image.area.y..image.area.bottom()).contains(y) && *x < image.area.right()
                    }
                })
            {
                redraw.push(index);
            }
        }
        if !updates.is_empty() && !self.hidden_cursor {
            self.hide_cursor()?;
        }
        self.flush_updates(updates)?;
        *retained_images = images;
        for index in moved {
            let image = &retained_images[index];
            let id = image
                .terminal_id
                .ok_or_else(|| io::Error::other("missing terminal ID for image"))?;
            queue!(
                self.backend,
                SavePosition,
                MoveTo(image.area.x, image.area.y)
            )?;
            self.backend
                .write_all(crate::pets::kitty_move_image(id, image.area).as_bytes())?;
            queue!(self.backend, RestorePosition)?;
        }
        for index in redraw {
            let placement = &mut retained_images[index];
            let id = placement
                .terminal_id
                .ok_or_else(|| io::Error::other("missing terminal ID for placement"))?;
            let kitty_placement = if virtual_placements {
                crate::pets::KittyPlacement::Virtual(id)
            } else {
                crate::pets::KittyPlacement::Cursor(id)
            };
            placement.file = placement
                .image
                .draw(
                    &mut self.backend,
                    placement.area,
                    placement.first_row,
                    kitty_placement,
                )
                .map_err(io::Error::other)?;
        }

        match cursor_position {
            None if !self.hidden_cursor => self.hide_cursor()?,
            None => {}
            Some(position) => {
                if self.cursor_style_changed || cursor_style != SetCursorStyle::DefaultUserShape {
                    self.set_cursor_style_with_repair(cursor_style)?;
                }
                self.set_cursor_position(position)?;
                self.show_cursor()?;
            }
        }

        self.swap_buffers();

        Backend::flush(&mut self.backend)?;

        Ok(())
    }

    /// Hides the cursor.
    pub fn hide_cursor(&mut self) -> io::Result<()> {
        self.backend.hide_cursor()?;
        self.hidden_cursor = true;
        Ok(())
    }

    /// Shows the cursor.
    pub fn show_cursor(&mut self) -> io::Result<()> {
        self.backend.show_cursor()?;
        self.hidden_cursor = false;
        Ok(())
    }

    /// Sets the visible terminal cursor style.
    pub fn set_cursor_style(&mut self, style: SetCursorStyle) -> io::Result<()> {
        let first_override =
            !self.cursor_style_changed && style != SetCursorStyle::DefaultUserShape;
        // Publish the first override under the same stdout lock as panic cleanup.
        let _lock = (first_override && self.tracks_stdout_cursor).then(|| io::stdout().lock());
        queue!(self.backend, style)?;
        if first_override {
            self.cursor_style_changed = true;
            if self.tracks_stdout_cursor {
                STDOUT_CURSOR_STYLED.store(true, Ordering::Relaxed);
            }
        }
        self.last_cursor_style = Some(style);
        Ok(())
    }

    /// Restores the user-configured terminal cursor style.
    pub fn reset_cursor_style(&mut self) -> io::Result<()> {
        self.set_cursor_style(SetCursorStyle::DefaultUserShape)
    }

    /// Gets the current cursor position.
    ///
    /// This is the position of the cursor after the last draw call.
    #[allow(dead_code)]
    pub fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.backend.get_cursor_position()
    }

    /// Sets the cursor position.
    pub fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        let position = position.into();
        self.backend.set_cursor_position(position)?;
        self.last_known_cursor_pos = position;
        Ok(())
    }

    /// Clear the terminal and force a full redraw on the next draw call.
    pub fn clear(&mut self) -> io::Result<()> {
        if self.viewport_area.is_empty() {
            return Ok(());
        }
        self.clear_after_position(self.viewport_area.as_position())
    }

    /// Clear from `position` through the end of the visible screen and force a full redraw.
    pub(crate) fn clear_after_position(&mut self, position: Position) -> io::Result<()> {
        self.backend.set_cursor_position(position)?;
        self.backend.clear_region(ClearType::AfterCursor)?;
        // Reset the back buffer to make sure the next update will redraw everything.
        self.invalidate_viewport();
        Ok(())
    }

    // The pet draws after the text frame. Mark its placeholder cells so the next diff
    // restores the underlying text when the sprite moves or disappears.
    pub(crate) fn mark_pet_placeholders(&mut self, request: Option<&crate::pets::AmbientPetDraw>) {
        if self.virtual_image_base.is_some()
            && let Some(sprite) = request
        {
            for pos in sprite.area().intersection(self.viewport_area).positions() {
                self.previous_buffer_mut()[pos].set_diff_option(CellDiffOption::AlwaysUpdate);
            }
        }
    }

    /// Force the next draw pass to repaint the entire viewport after raw terminal
    /// operations move screen content outside ratatui's knowledge. Resetting the
    /// diff buffer alone would leave default-style spaces equal to their previous
    /// cells, allowing stale terminal content to show through those spaces.
    pub fn invalidate_viewport(&mut self) {
        let previous_buffer = self.previous_buffer_mut();
        previous_buffer.reset();
        for cell in &mut previous_buffer.content {
            cell.set_diff_option(CellDiffOption::AlwaysUpdate);
        }
    }

    /// Clear the entire visible screen (not just the viewport) and force a full redraw.
    pub fn clear_visible_screen(&mut self) -> io::Result<()> {
        let home = Position { x: 0, y: 0 };
        // Some terminals (notably Terminal.app) behave more reliably if we pair ED2
        // with an explicit cursor-home before/after, matching the common `clear`
        // sequence (`CSI 2J` + `CSI H`).
        self.set_cursor_position(home)?;
        self.backend.clear_region(ClearType::All)?;
        self.set_cursor_position(home)?;
        std::io::Write::flush(&mut self.backend)?;
        self.visible_history_rows = 0;
        self.invalidate_viewport();
        Ok(())
    }

    /// Hard-reset scrollback + visible screen using an explicit ANSI sequence.
    ///
    /// Some terminals behave more reliably when purge + clear are emitted as a
    /// single ANSI sequence instead of separate backend commands.
    pub fn clear_scrollback_and_visible_screen_ansi(&mut self) -> io::Result<()> {
        if self.viewport_area.is_empty() {
            return Ok(());
        }

        // Reset scroll region + style state, home cursor, clear screen, purge scrollback.
        // The order matches the common shell `clear && printf '\\e[3J'` behavior.
        write!(self.backend, "\x1b[r\x1b[0m\x1b[H\x1b[2J\x1b[3J\x1b[H")?;
        std::io::Write::flush(&mut self.backend)?;
        self.last_known_cursor_pos = Position { x: 0, y: 0 };
        self.visible_history_rows = 0;
        self.invalidate_viewport();
        Ok(())
    }

    pub(crate) fn note_history_rows_inserted(&mut self, inserted_rows: u16) {
        self.visible_history_rows = self
            .visible_history_rows
            .saturating_add(inserted_rows)
            .min(self.viewport_area.top());
    }

    /// Clears the inactive buffer and swaps it with the current buffer
    pub fn swap_buffers(&mut self) {
        self.previous_buffer_mut().reset();
        self.current = 1 - self.current;
    }

    /// Queries the real size of the backend.
    pub fn size(&self) -> io::Result<Size> {
        #[cfg(test)]
        if let Some(size) = self.screen_size_override {
            return Ok(size);
        }
        self.backend.size()
    }
}

use ratatui::buffer::Cell;

#[derive(Debug, IsVariant)]
enum DrawCommand {
    Put { x: u16, y: u16, cell: Cell },
    ClearToEnd { x: u16, y: u16 },
}

fn diff_buffers(a: &Buffer, b: &Buffer) -> Vec<DrawCommand> {
    let next_buffer = &b.content;

    let mut updates = vec![];
    let mut last_nonblank_columns = vec![0; a.area.height as usize];
    for y in 0..a.area.height {
        let row_start = y as usize * a.area.width as usize;
        let row_end = row_start + a.area.width as usize;
        let previous_row = &a.content[row_start..row_end];
        let row = &next_buffer[row_start..row_end];

        // Only erase a tail of blanks with the default background. Apple Terminal can
        // lose a background applied by an erase when a later frame clears part of
        // the row. Printed spaces keep their color when the diff skips them.
        let mut last_nonblank_column = 0usize;
        let mut column = 0usize;
        while column < row.len() {
            let cell = &row[column];
            let width = usize::from(cell.cell_width());
            // A trailing clear must neither swallow a forced repaint nor erase skipped cells.
            if cell.symbol() != " "
                || cell.bg != Color::Reset
                || cell.modifier != Modifier::empty()
                || matches!(
                    cell.diff_option,
                    CellDiffOption::AlwaysUpdate | CellDiffOption::Skip
                )
            {
                last_nonblank_column = column + (width.saturating_sub(1));
            }
            column += width.max(1); // treat zero-width symbols as width 1
        }

        let clear_start = last_nonblank_column + 1;
        if clear_start < row.len() {
            // Equal cached tails need no clear when the buffers reflect the terminal.
            // Viewport invalidation marks old cells, so out-of-band writes force inequality.
            let tail_changed = previous_row[clear_start..] != row[clear_start..];

            // Wide-glyph continuation cells look blank, so an equal tail can still overlap
            // a glyph whose leader lies before the clear boundary.
            let wide_char_overlaps_tail = previous_row[..clear_start]
                .iter()
                .enumerate()
                .rev()
                .find(|(_, cell)| cell.symbol() != " " || cell.cell_width() > 1)
                .is_some_and(|(column, cell)| {
                    column + usize::from(cell.cell_width()) > clear_start
                });
            if tail_changed || wide_char_overlaps_tail {
                let (x, y) = a.pos_of(row_start + clear_start);
                updates.push(DrawCommand::ClearToEnd { x, y });
            }
        }

        last_nonblank_columns[y as usize] = last_nonblank_column as u16;
    }

    // Preserve Ratatui's native Skip, AlwaysUpdate, and multi-width diff semantics.
    let mut cell_updates = a.diff_iter(b).collect::<Vec<_>>();
    // Ratatui's ForcedWidth path skips trailing-cell invalidation when a styled wide cell shrinks.
    let visible_on_blank = Modifier::REVERSED
        .union(Modifier::UNDERLINED)
        .union(Modifier::SLOW_BLINK)
        .union(Modifier::RAPID_BLINK)
        .union(Modifier::CROSSED_OUT);
    for (i, (current, previous)) in next_buffer.iter().zip(a.content.iter()).enumerate() {
        let CellDiffOption::ForcedWidth(current_width) = current.diff_option else {
            continue;
        };
        let current_width = usize::from(current_width.get());
        let previous_width = usize::from(previous.cell_width());
        if previous_width <= current_width
            || (previous.bg == Color::Reset && !previous.modifier.intersects(visible_on_blank))
        {
            continue;
        }

        for (index, cell) in next_buffer
            .iter()
            .enumerate()
            .skip(i + current_width)
            .take(previous_width - current_width)
        {
            #[allow(deprecated)]
            let is_skip = cell.diff_option == CellDiffOption::Skip
                || (cell.skip && cell.diff_option == CellDiffOption::None);
            if !is_skip {
                let (x, y) = a.pos_of(index);
                cell_updates.push((x, y, cell));
            }
        }
    }
    cell_updates.sort_unstable_by_key(|(x, y, _)| (*y, *x));
    cell_updates.dedup_by_key(|(x, y, _)| (*y, *x));

    for (x, y, cell) in cell_updates {
        let row = usize::from(y - a.area.y);
        if x <= last_nonblank_columns[row] {
            updates.push(DrawCommand::Put {
                x,
                y,
                cell: cell.clone(),
            });
        }
    }
    updates
}

fn draw<I>(writer: &mut impl Write, commands: I) -> io::Result<()>
where
    I: Iterator<Item = DrawCommand>,
{
    // Disabled crossterm colors emit an empty SGR that also resets non-color attributes.
    let color_enabled = !Colored::ansi_color_disabled_memoized();
    let mut fg = Color::Reset;
    let mut bg = Color::Reset;
    let mut modifier = Modifier::empty();
    let mut last_pos: Option<Position> = None;
    let mut active_hyperlink: Option<String> = None;
    for command in commands {
        let (x, y) = match &command {
            DrawCommand::Put { x, y, .. } => (x, y),
            DrawCommand::ClearToEnd { x, y } => (x, y),
        };
        let hyperlink = match &command {
            DrawCommand::Put { cell, .. } => osc8_hyperlink_parts(cell.symbol()),
            DrawCommand::ClearToEnd { .. } => None,
        };
        let destination = hyperlink.map(|(destination, _)| destination);
        let hyperlink_changed = active_hyperlink.as_deref() != destination;
        if hyperlink_changed && active_hyperlink.is_some() {
            queue!(writer, Print("\x1b]8;;\x07"))?;
        }
        // Move the cursor if the previous location was not (x - 1, y)
        if !matches!(last_pos, Some(p) if *x == p.x + 1 && *y == p.y) {
            queue!(writer, MoveTo(*x, *y))?;
        }
        last_pos = Some(Position { x: *x, y: *y });
        match &command {
            DrawCommand::Put { cell, .. } => {
                if cell.modifier != modifier {
                    let diff = ModifierDiff {
                        from: modifier,
                        to: cell.modifier,
                    };
                    diff.queue(writer)?;
                    modifier = cell.modifier;
                }
                if color_enabled && (cell.fg != fg || cell.bg != bg) {
                    queue!(
                        writer,
                        SetColors(Colors::new(
                            cell.fg.into_crossterm(),
                            cell.bg.into_crossterm()
                        ))
                    )?;
                    fg = cell.fg;
                    bg = cell.bg;
                }

                if hyperlink_changed && let Some(destination) = destination {
                    queue!(writer, Print(format!("\x1b]8;;{destination}\x07")))?;
                }
                let symbol = hyperlink.map_or_else(|| cell.symbol(), |(_, visible)| visible);
                queue!(writer, Print(symbol))?;
            }
            DrawCommand::ClearToEnd { .. } => {
                queue!(writer, SetAttribute(crossterm::style::Attribute::Reset))?;
                modifier = Modifier::empty();
                fg = Color::Reset;
                bg = Color::Reset;
                queue!(writer, Clear(crossterm::terminal::ClearType::UntilNewLine))?;
            }
        }
        if hyperlink_changed {
            active_hyperlink = destination.map(str::to_owned);
        }
    }
    if active_hyperlink.is_some() {
        queue!(writer, Print("\x1b]8;;\x07"))?;
    }

    queue!(
        writer,
        SetForegroundColor(crossterm::style::Color::Reset),
        SetBackgroundColor(crossterm::style::Color::Reset),
        SetAttribute(crossterm::style::Attribute::Reset),
    )?;

    Ok(())
}

/// The `ModifierDiff` struct is used to calculate the difference between two `Modifier`
/// values. This is useful when updating the terminal display, as it allows for more
/// efficient updates by only sending the necessary changes.
pub(crate) struct ModifierDiff {
    pub from: Modifier,
    pub to: Modifier,
}

impl ModifierDiff {
    pub(crate) fn queue<W: io::Write>(self, w: &mut W) -> io::Result<()> {
        use crossterm::style::Attribute as CAttribute;
        let removed = self.from - self.to;
        if removed.contains(Modifier::REVERSED) {
            queue!(w, SetAttribute(CAttribute::NoReverse))?;
        }
        let intensity = Modifier::BOLD | Modifier::DIM;
        let mut added = self.to - self.from;
        if removed.intersects(intensity) {
            // SGR 22 clears both intensities, including one the next cell may retain.
            queue!(w, SetAttribute(CAttribute::NormalIntensity))?;
            added |= self.to & intensity;
        }
        if removed.contains(Modifier::ITALIC) {
            queue!(w, SetAttribute(CAttribute::NoItalic))?;
        }
        if removed.contains(Modifier::UNDERLINED) {
            queue!(w, SetAttribute(CAttribute::NoUnderline))?;
        }
        if removed.contains(Modifier::CROSSED_OUT) {
            queue!(w, SetAttribute(CAttribute::NotCrossedOut))?;
        }
        if removed.contains(Modifier::SLOW_BLINK) || removed.contains(Modifier::RAPID_BLINK) {
            queue!(w, SetAttribute(CAttribute::NoBlink))?;
        }

        if added.contains(Modifier::REVERSED) {
            queue!(w, SetAttribute(CAttribute::Reverse))?;
        }
        if added.contains(Modifier::BOLD) {
            queue!(w, SetAttribute(CAttribute::Bold))?;
        }
        if added.contains(Modifier::ITALIC) {
            queue!(w, SetAttribute(CAttribute::Italic))?;
        }
        if added.contains(Modifier::UNDERLINED) {
            queue!(w, SetAttribute(CAttribute::Underlined))?;
        }
        if added.contains(Modifier::DIM) {
            queue!(w, SetAttribute(CAttribute::Dim))?;
        }
        if added.contains(Modifier::CROSSED_OUT) {
            queue!(w, SetAttribute(CAttribute::CrossedOut))?;
        }
        if added.contains(Modifier::SLOW_BLINK) {
            queue!(w, SetAttribute(CAttribute::SlowBlink))?;
        }
        if added.contains(Modifier::RAPID_BLINK) {
            queue!(w, SetAttribute(CAttribute::RapidBlink))?;
        }

        Ok(())
    }
}
