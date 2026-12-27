const BLOCK: usize = 2048;

fn both(field: &mut [u8], n: u32) {
    field[..4].copy_from_slice(&n.to_le_bytes());
    field[4..8].copy_from_slice(&n.to_be_bytes());
}

fn record(slot: &mut [u8], name: &[u8], block: u32, size: u32, flags: u8) {
    let length = (33 + name.len()).next_multiple_of(2);
    slot[..length].fill(0);
    slot[0] = length as u8;
    both(&mut slot[2..10], block);
    both(&mut slot[10..18], size);
    slot[25] = flags;
    slot[28..32].copy_from_slice(&[1, 0, 0, 1]);
    slot[32] = name.len() as u8;
    slot[33..33 + name.len()].copy_from_slice(name);
}

pub fn add(iso: &mut [u8], dir: usize, name: &[u8], block: u32, size: u32, flags: u8) {
    let mut p = dir * BLOCK;
    while iso[p] != 0 {
        p += usize::from(iso[p]);
    }
    record(&mut iso[p..(dir + 1) * BLOCK], name, block, size, flags);
}

pub fn iso(wim: &[u8], fragmented: bool) -> Vec<u8> {
    let mut iso = vec![0; 48 * BLOCK];
    let pvd = &mut iso[16 * BLOCK..17 * BLOCK];
    pvd[..7].copy_from_slice(b"\x01CD001\x01");
    both(&mut pvd[80..88], 48);
    pvd[120..128].copy_from_slice(&[1, 0, 0, 1, 1, 0, 0, 1]);
    pvd[128..132].copy_from_slice(&[0, 8, 8, 0]);
    record(&mut pvd[156..190], &[0], 18, 2048, 2);
    iso[17 * BLOCK..17 * BLOCK + 7].copy_from_slice(b"\xffCD001\x01");
    add(&mut iso, 18, b"SOURCES", 19, 2048, 2);
    add(&mut iso, 18, b"EFI", 20, 2048, 2);
    add(&mut iso, 20, b"BOOT", 21, 2048, 2);
    add(&mut iso, 21, b"BOOTX64.EFI;1", 22, 3, 0);
    iso[22 * BLOCK..22 * BLOCK + 3].copy_from_slice(b"efi");
    add(&mut iso, 19, b"BOOT.WIM", 23, 4, 0);
    iso[23 * BLOCK..23 * BLOCK + 4].copy_from_slice(b"boot");
    let name = b"INSTALL.WIM;1";
    let mut tail = wim;
    if fragmented {
        add(&mut iso, 19, name, 40, 2048, 128);
        iso[40 * BLOCK..41 * BLOCK].copy_from_slice(&wim[..BLOCK]);
        tail = &wim[BLOCK..];
    }
    add(&mut iso, 19, name, 24, tail.len() as u32, 0);
    iso[24 * BLOCK..24 * BLOCK + tail.len()].copy_from_slice(tail);
    iso
}
