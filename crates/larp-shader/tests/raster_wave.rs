// Table 0 + 0x780 is an R32_UINT UAV, not a four-channel color buffer.
// A float load and a bitcast can pass output tests on a forgiving driver.
#[test]
fn wave_raster_tile_list_uses_a_single_unsigned_word() {
    let source = include_str!("../../../shaders/replace/b8f3f7979d6bbc50.compute.wave.hlsl");
    let code: String = source
        .lines()
        .map(|line| line.split_once("//").map_or(line, |(text, _)| text))
        .flat_map(str::split_whitespace)
        .collect();
    assert!(code.contains("RWBuffer<uint>words=ResourceDescriptorHeap[min(list_word(table0,1920u),NULL_SLOT)];"));
    assert!(code.contains("word=words[min((count<<1u)+gid,MAX_ELEMENT)];"));
    for (class, rank) in [("k0", "below0"), ("k1", "below1")] {
        let store = format!("words[min(destination({class},bucket,t,{rank},wsize),MAX_ELEMENT)]=value;");
        assert!(code.contains(&store), "missing packed word store for {class}");
    }
}
