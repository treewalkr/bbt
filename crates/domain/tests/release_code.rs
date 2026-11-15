use bbt_domain::release_code;

#[test]
fn finds_the_code_in_real_titles() {
    for (title, code) in [
        ("[Remaster]MIDA-859", "MIDA-859"),
        ("[Upscale - 1080P] - [Studio] MIDA-859", "MIDA-859"),
        ("ABF-399-LTX [ตัวอย่าง AI]", "ABF-399"),
        ("[4K 60fps] - [Actress Name] CAWB-078", "CAWB-078"),
        ("cawb-078 lower case", "CAWB-078"),
        ("CAWB-0078", "CAWB-078"),
        ("PRED-909 ชื่อเรื่องตัวอย่างภาษาไทย", "PRED-909"),
    ] {
        assert_eq!(release_code(title).as_deref(), Some(code), "{title}");
    }
}

#[test]
fn ignores_things_that_are_not_codes() {
    for title in [
        "Model Name - PART 1 52 videos 2021-2026",
        "คลิปตัวอย่าง Sample Name888 ไม่มีรหัส",
        "MIDA ขนาด 720P รวมหลายเรื่อง MIDA-(101,102,103)",
        "Asian mix Vol 171",
        "X-1000 one letter",
        "ABCDEFG-123 seven letters",
        "ABC-12 two digits",
        "ABC-1234X glued",
        "",
    ] {
        assert_eq!(release_code(title), None, "{title}");
    }
}
