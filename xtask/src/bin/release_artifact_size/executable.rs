//! Inspect the exact bytes that were counted and hashed. A matching image kind
//! and CPU do not identify a Linux ABI or prove the program works on its target.

use object::read::elf::{Dyn, ElfFile64, ProgramHeader};
use object::read::macho::Segment;
use object::{
    Architecture, File, FileFlags, Object, ObjectKind, ObjectSegment, SegmentFlags, elf, macho, pe,
};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) struct ExecutableIdentity {
    pub(super) format: &'static str,
    pub(super) architecture: &'static str,
}

// PT_INTERP alone would admit libc.so and exclude static PIE on musl.
// The loader stops at DT_NULL, so a trailing PIE flag cannot change the kind.
fn is_elf_executable(file: &ElfFile64<'_>) -> bool {
    let endian = file.endian();
    let executable = match file.kind() {
        ObjectKind::Executable => true,
        ObjectKind::Dynamic => file.elf_program_headers().iter().any(|header| {
            let Ok(Some(entries)) = header.dynamic(endian, file.data()) else { return false };
            entries.iter().take_while(|entry| entry.tag32(endian) != Some(elf::DT_NULL)).any(
                |entry| {
                    entry.tag32(endian) == Some(elf::DT_FLAGS_1)
                        && entry.val32(endian).is_some_and(|flags| flags & elf::DF_1_PIE != 0)
                },
            )
        }),
        _ => false,
    };
    executable
        && file.segments().any(|segment| {
            matches!(segment.flags(), SegmentFlags::Elf { p_flags } if p_flags & elf::PF_X != 0)
                && matches!(segment.data_range(file.entry(), 1), Ok(Some(_)))
        })
}

pub(super) fn detect(bytes: &[u8]) -> Option<ExecutableIdentity> {
    let image = File::parse(bytes).ok()?;
    let entry = image.entry();
    if entry == 0 || !image.is_little_endian() {
        return None;
    }
    let architecture = match image.architecture() {
        Architecture::X86_64 => "x86_64",
        Architecture::Aarch64 => "aarch64",
        _ => return None,
    };
    let format = match &image {
        File::Elf64(elf) if is_elf_executable(elf) => "elf",
        File::Pe64(file) if file.kind() == ObjectKind::Executable => {
            if !matches!(file.flags(), FileFlags::Coff { characteristics }
                    if characteristics & pe::IMAGE_FILE_EXECUTABLE_IMAGE != 0)
                || !file.segments().any(|section| {
                    matches!(section.flags(), SegmentFlags::Coff { characteristics }
                        if characteristics & pe::IMAGE_SCN_MEM_EXECUTE != 0)
                        && matches!(section.data_range(entry, 1), Ok(Some(_)))
                })
            {
                return None;
            }
            "pe"
        }
        File::MachO64(file) if file.kind() == ObjectKind::Executable => {
            // The LC_MAIN entry point is a file offset, unlike ELF/PE addresses.
            if !file.segments().any(|segment| {
                let (offset, size) = segment.file_range();
                segment.macho_segment().initprot(file.endian()) & macho::VM_PROT_EXECUTE != 0
                    && entry.checked_sub(offset).is_some_and(|within| within < size)
                    && segment.data().is_ok()
            }) {
                return None;
            }
            "mach-o"
        }
        _ => return None,
    };
    Some(ExecutableIdentity { format, architecture })
}
