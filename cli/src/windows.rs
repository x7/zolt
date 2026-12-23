//! Writes Windows programs without needing a linker.
//!
//! The result is a copy of `zolt_launcher.exe`, which holds the runtime
//! library, with three sections added at the end: the compiled code, its
//! data, and a new list of the addresses that Windows has to adjust when it
//! loads the program somewhere else. See `runtime/src/launcher.rs`.

use object::read::coff::CoffFile;
use object::pe::SectionFlags;
use object::{
    pe, Object, ObjectSection, ObjectSymbol, RelocationFlags, RelocationTarget, SectionIndex,
    SectionKind, SymbolIndex,
};
use std::collections::HashMap;

const MARKER: &[u8; 16] = b"zolt launcher 01";
const PAGE: u32 = 0x1000;
const SECTION_HEADER: usize = 40;
/// Where the list of data directories has the one for relocations.
const RELOCATION_DIRECTORY: usize = 112 + 5 * 8;
const DEBUG_DIRECTORY: usize = 112 + 6 * 8;

type Problem = String;

/// Adds an object file to the launcher and returns the finished program.
pub fn link(launcher: &[u8], object: &[u8]) -> Result<Vec<u8>, Problem> {
    let mut image = Image::read(launcher)?;
    let object = CoffFile::<&[u8]>::parse(object).map_err(|error| error.to_string())?;
    let runtime = image.runtime_symbols()?;

    // Give every section of the object a place in memory.
    let mut code = Section::new(image.next_address());
    let mut placed = HashMap::new();
    for section in object.sections() {
        if section.kind() == SectionKind::Text {
            placed.insert(section.index(), code.add(&section)?);
        }
    }
    let mut data = Section::new(align(code.end(), PAGE));
    for section in object.sections() {
        let is_data = matches!(
            section.kind(),
            SectionKind::Data | SectionKind::ReadOnlyData | SectionKind::UninitializedData
        );
        if is_data {
            placed.insert(section.index(), data.add(&section)?);
        }
    }

    // Fill in the addresses that the code and data refer to.
    let mut adjusted = Vec::new();
    for section in object.sections() {
        let Some(&start) = placed.get(&section.index()) else {
            continue;
        };
        let target = if start >= data.address { &mut data } else { &mut code };
        for (offset, relocation) in section.relocations() {
            let RelocationTarget::Symbol(symbol) = relocation.target() else {
                return Err("a relocation without a symbol".to_string());
            };
            let RelocationFlags::Coff { typ } = relocation.flags() else {
                return Err("a relocation of an unknown kind".to_string());
            };
            let address = find_symbol(&object, symbol, &placed, &runtime)?;
            let place = start + offset as u32;
            let position = (place - target.address) as usize;
            match typ {
                pe::IMAGE_REL_AMD64_ADDR64 => {
                    let old = read_u64(&target.contents, position)?;
                    let value = old.wrapping_add(image.base).wrapping_add(u64::from(address));
                    write(&mut target.contents, position, &value.to_le_bytes())?;
                    adjusted.push(place);
                }
                pe::IMAGE_REL_AMD64_REL32 => {
                    let old = read_u32(&target.contents, position)?;
                    let value = old.wrapping_add(address).wrapping_sub(place + 4);
                    write(&mut target.contents, position, &value.to_le_bytes())?;
                }
                _ => return Err(format!("a relocation of the unknown kind {typ}")),
            }
        }
    }

    let main = object
        .symbol_by_name("main")
        .ok_or("the compiled code has no `main`")?;
    let main = find_symbol(&object, main.index(), &placed, &runtime)?;
    adjusted.push(image.set_main(main)?);

    let mut relocations = Section::new(align(data.end(), PAGE));
    relocations.contents = image.old_relocations()?;
    relocations.contents.extend(relocation_blocks(adjusted));
    image.set_relocations(&relocations)?;

    const READ: SectionFlags = pe::IMAGE_SCN_MEM_READ;
    const DATA: SectionFlags = pe::IMAGE_SCN_CNT_INITIALIZED_DATA;
    let code_flags = pe::IMAGE_SCN_CNT_CODE | pe::IMAGE_SCN_MEM_EXECUTE | READ;
    let sections = [
        (b".kcode\0\0", code, code_flags),
        (b".kdata\0\0", data, DATA | READ | pe::IMAGE_SCN_MEM_WRITE),
        (b".kreloc\0", relocations, DATA | READ | pe::IMAGE_SCN_MEM_DISCARDABLE),
    ];
    image.finish(sections)
}

/// Finds a symbol's address, counted from the start of the program.
fn find_symbol(
    object: &CoffFile,
    index: SymbolIndex,
    placed: &HashMap<SectionIndex, u32>,
    runtime: &HashMap<String, u32>,
) -> Result<u32, Problem> {
    let symbol = object.symbol_by_index(index).map_err(|error| error.to_string())?;
    if let Some(section) = symbol.section_index() {
        let start = placed.get(&section).ok_or("a symbol in a section that isn't used")?;
        return Ok(start + symbol.address() as u32);
    }
    let name = symbol.name().map_err(|error| error.to_string())?;
    match runtime.get(name) {
        Some(&address) => Ok(address),
        None => Err(format!("the runtime library has no `{name}`")),
    }
}

/// Lists addresses the way Windows wants them: grouped by page.
fn relocation_blocks(mut addresses: Vec<u32>) -> Vec<u8> {
    const ADDRESS_64: u16 = 10 << 12;
    addresses.sort_unstable();
    let mut output = Vec::new();
    for page in addresses.chunk_by(|a, b| a / PAGE == b / PAGE) {
        // Blocks are padded to a multiple of four bytes.
        let count = page.len().next_multiple_of(2);
        output.extend_from_slice(&(page[0] / PAGE * PAGE).to_le_bytes());
        output.extend_from_slice(&(8 + count as u32 * 2).to_le_bytes());
        for address in page {
            output.extend_from_slice(&(ADDRESS_64 | (address % PAGE) as u16).to_le_bytes());
        }
        if page.len() < count {
            output.extend_from_slice(&[0, 0]);
        }
    }
    output
}

/// One of the added sections.
struct Section {
    /// Counted from the start of the program in memory.
    address: u32,
    contents: Vec<u8>,
}

impl Section {
    fn new(address: u32) -> Section {
        Section {
            address,
            contents: Vec::new(),
        }
    }

    fn end(&self) -> u32 {
        self.address + self.contents.len() as u32
    }

    fn add<'a>(&mut self, section: &impl ObjectSection<'a>) -> Result<u32, Problem> {
        let start = self.contents.len().next_multiple_of(section.align().max(16) as usize);
        let contents = section.data().map_err(|error| error.to_string())?;
        self.contents.resize(start, 0);
        self.contents.extend_from_slice(contents);
        // Uninitialized sections have a size but no contents.
        self.contents.resize(start + section.size() as usize, 0);
        Ok(self.address + start as u32)
    }
}

/// The launcher: a program file that is being changed.
struct Image {
    bytes: Vec<u8>,
    /// Positions of the headers in the file.
    coff_header: usize,
    optional_header: usize,
    section_headers: usize,
    section_count: usize,
    /// Where the program would like to be in memory.
    base: u64,
    file_alignment: u32,
}

impl Image {
    fn read(file: &[u8]) -> Result<Image, Problem> {
        let header = read_u32(file, 0x3C)? as usize;
        let coff_header = header + 4;
        let optional_header = coff_header + 20;
        let is_x64 = read_u16(file, coff_header)? == pe::IMAGE_FILE_MACHINE_AMD64.0;
        let is_64_bit = read_u16(file, optional_header)? == pe::IMAGE_NT_OPTIONAL_HDR64_MAGIC;
        if file.get(header..coff_header) != Some(b"PE\0\0") || !is_x64 || !is_64_bit {
            return Err("the launcher isn't a 64-bit Windows program".to_string());
        }
        let optional_size = read_u16(file, coff_header + 16)? as usize;
        Ok(Image {
            coff_header,
            optional_header,
            section_headers: optional_header + optional_size,
            section_count: read_u16(file, coff_header + 2)? as usize,
            base: read_u64(file, optional_header + 24)?,
            file_alignment: read_u32(file, optional_header + 36)?,
            bytes: file.to_vec(),
        })
    }

    /// The numbers in a section header: size in memory, address, size in the
    /// file, position in the file.
    fn section(&self, index: usize) -> Result<[u32; 4], Problem> {
        let header = self.section_headers + index * SECTION_HEADER;
        let number = |offset| read_u32(&self.bytes, header + offset);
        Ok([number(8)?, number(12)?, number(16)?, number(20)?])
    }

    fn next_address(&self) -> u32 {
        let size = read_u32(&self.bytes, self.optional_header + 56).unwrap_or(0);
        align(size, PAGE)
    }

    /// Turns an address in memory into a position in the file.
    fn file_position(&self, address: u32) -> Result<usize, Problem> {
        for index in 0..self.section_count {
            let [_, start, size, position] = self.section(index)?;
            if address >= start && address - start < size {
                return Ok((position + address - start) as usize);
            }
        }
        Err("the launcher refers to something outside of itself".to_string())
    }

    fn memory_address(&self, wanted: usize) -> Result<u32, Problem> {
        for index in 0..self.section_count {
            let [_, start, size, position] = self.section(index)?;
            let position = position as usize;
            if wanted >= position && wanted - position < size as usize {
                return Ok(start + (wanted - position) as u32);
            }
        }
        Err("the launcher refers to something outside of itself".to_string())
    }

    /// Follows a pointer stored in the file.
    fn pointer(&self, position: usize) -> Result<u32, Problem> {
        Ok(read_u64(&self.bytes, position)?.wrapping_sub(self.base) as u32)
    }

    fn marker(&self) -> Result<usize, Problem> {
        memchr::memmem::find(&self.bytes, MARKER)
            .ok_or_else(|| "the launcher doesn't belong to this version of Zolt".to_string())
    }

    fn runtime_symbols(&self) -> Result<HashMap<String, u32>, Problem> {
        let marker = self.marker()?;
        let table = self.file_position(self.pointer(marker + 16)?)?;
        let count = read_u64(&self.bytes, marker + 24)? as usize;
        let mut symbols = HashMap::new();
        for index in 0..count {
            let entry = table + index * 24;
            let start = self.file_position(self.pointer(entry)?)?;
            let length = read_u64(&self.bytes, entry + 8)? as usize;
            let name = self.bytes.get(start..start + length).ok_or("a broken name")?;
            let name = String::from_utf8_lossy(name).into_owned();
            symbols.insert(name, self.pointer(entry + 16)?);
        }
        Ok(symbols)
    }

    /// Fills in the function to run and returns where its address is stored.
    fn set_main(&mut self, main: u32) -> Result<u32, Problem> {
        let position = self.marker()? + 32;
        let value = self.base + u64::from(main);
        write(&mut self.bytes, position, &value.to_le_bytes())?;
        self.memory_address(position)
    }

    fn old_relocations(&self) -> Result<Vec<u8>, Problem> {
        let directory = self.optional_header + RELOCATION_DIRECTORY;
        let address = read_u32(&self.bytes, directory)?;
        let size = read_u32(&self.bytes, directory + 4)? as usize;
        if size == 0 {
            return Ok(Vec::new());
        }
        let start = self.file_position(address)?;
        let contents = self.bytes.get(start..start + size).ok_or("broken relocations")?;
        Ok(contents.to_vec())
    }

    fn set_relocations(&mut self, section: &Section) -> Result<(), Problem> {
        let directory = self.optional_header + RELOCATION_DIRECTORY;
        let size = section.contents.len() as u32;
        write(&mut self.bytes, directory, &section.address.to_le_bytes())?;
        write(&mut self.bytes, directory + 4, &size.to_le_bytes())
    }

    /// Puts the file together: headers, old sections, new sections.
    fn finish(mut self, added: [(&[u8; 8], Section, SectionFlags); 3]) -> Result<Vec<u8>, Problem> {
        let old_headers_end = self.section_headers + self.section_count * SECTION_HEADER;
        let new_headers_end = old_headers_end + added.len() * SECTION_HEADER;
        let headers_size = align(new_headers_end as u32, self.file_alignment);
        if headers_size > PAGE {
            return Err("the launcher has too many sections".to_string());
        }

        let mut contents = Vec::new();
        for index in 0..self.section_count {
            let [_, _, size, position] = self.section(index)?;
            if size == 0 {
                continue;
            }
            // Sections can move in the file, since the headers got longer.
            let new_position = headers_size + contents.len() as u32;
            let header = self.section_headers + index * SECTION_HEADER;
            let (start, end) = (position as usize, (position + size) as usize);
            contents.extend_from_slice(self.bytes.get(start..end).ok_or("a broken section")?);
            contents.resize(align(contents.len() as u32, self.file_alignment) as usize, 0);
            write(&mut self.bytes, header + 20, &new_position.to_le_bytes())?;
        }

        let mut headers = self.bytes[..old_headers_end].to_vec();
        let mut end = 0;
        for (name, section, flags) in &added {
            let size = section.contents.len() as u32;
            let file_size = align(size, self.file_alignment);
            headers.extend_from_slice(*name);
            for number in [
                size,
                section.address,
                file_size,
                headers_size + contents.len() as u32,
                0,
                0,
                0,
                flags.0,
            ] {
                headers.extend_from_slice(&number.to_le_bytes());
            }
            contents.extend_from_slice(&section.contents);
            contents.resize(align(contents.len() as u32, self.file_alignment) as usize, 0);
            end = align(section.end(), PAGE);
        }
        headers.resize(headers_size as usize, 0);

        let count = (self.section_count + added.len()) as u16;
        write(&mut headers, self.coff_header + 2, &count.to_le_bytes())?;
        // The symbol table was left out.
        write(&mut headers, self.coff_header + 8, &[0; 8])?;
        write(&mut headers, self.optional_header + 56, &end.to_le_bytes())?;
        write(&mut headers, self.optional_header + 60, &headers_size.to_le_bytes())?;
        // Programs don't need a checksum, and the old one is wrong now.
        write(&mut headers, self.optional_header + 64, &[0; 4])?;
        // This has file positions in it that aren't right anymore.
        write(&mut headers, self.optional_header + DEBUG_DIRECTORY, &[0; 8])?;
        headers.extend(contents);
        Ok(headers)
    }
}

fn align(number: u32, alignment: u32) -> u32 {
    number.next_multiple_of(alignment)
}

fn read<const SIZE: usize>(bytes: &[u8], position: usize) -> Result<[u8; SIZE], Problem> {
    bytes
        .get(position..position + SIZE)
        .and_then(|found| found.try_into().ok())
        .ok_or_else(|| "a file ended too early".to_string())
}

fn read_u16(bytes: &[u8], position: usize) -> Result<u16, Problem> {
    read(bytes, position).map(u16::from_le_bytes)
}

fn read_u32(bytes: &[u8], position: usize) -> Result<u32, Problem> {
    read(bytes, position).map(u32::from_le_bytes)
}

fn read_u64(bytes: &[u8], position: usize) -> Result<u64, Problem> {
    read(bytes, position).map(u64::from_le_bytes)
}

fn write(bytes: &mut [u8], position: usize, new: &[u8]) -> Result<(), Problem> {
    let place = bytes
        .get_mut(position..position + new.len())
        .ok_or("a file ended too early")?;
    place.copy_from_slice(new);
    Ok(())
}
