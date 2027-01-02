//! The functions a scoped query may call. Anything else is refused: a function
//! can read a table, a file or another server without naming it in the query.
//!
//! The names are those the masking tracer follows, copied because that file
//! keeps its lists private.

pub(super) fn is_known_function(name: &str) -> bool {
    const KNOWN: &str = "\
        abs acos age any_value anylast arbitrary argmax argmin array array_agg array_append \
        array_cat array_concat array_contains array_distinct array_join array_length array_lower \
        array_max array_min array_position array_remove array_size array_slice array_sort \
        array_to_string array_upper ascii asin atan atan2 avg bin binary bit_and bit_count \
        bit_length bit_or bit_xor bool_and bool_or btrim cast cbrt ceil ceiling char char_length \
        character_length charindex chr coalesce concat concat_ws contains convert corr cos cosh \
        cot covar_pop covar_samp crc32 cume_dist curdate current_database current_date \
        current_schema current_time current_timestamp current_user curtime database date date_add \
        date_bin date_diff date_format date_part date_sub date_trunc dateadd datediff \
        datefromparts datename datepart datetime2 datetime_add datetime_diff datetime_sub \
        datetime_trunc day dayname dayofmonth dayofweek dayofyear db_name decimal decode degrees \
        dense_rank difference div endswith eomonth epoch every exp extract field find_in_set first \
        first_value float floor format format_date format_datetime format_timestamp formatrow \
        from_unixtime gen_random_uuid getdate getutcdate greatest group_concat grouping \
        grouping_id hash hex hour if ifnull iif initcap instr isdate isjson isnull isnumeric \
        json_agg json_array json_array_length json_arrayagg json_build_array json_build_object \
        json_contains json_extract json_extract_path json_extract_path_text json_extract_scalar \
        json_extract_string json_group_array json_group_object json_keys json_length json_object \
        json_object_agg json_objectagg json_query json_serialize json_strip_nulls json_type \
        json_typeof json_unquote json_valid json_value jsonb_agg jsonb_array_length \
        jsonb_build_array jsonb_build_object jsonb_extract_path jsonb_extract_path_text \
        jsonb_object_agg jsonb_pretty jsonb_set jsonb_strip_nulls jsonb_typeof jsonextract \
        jsonextractstring julianday kurtosis lag last last_day last_value lcase lead least left \
        len length list list_agg list_value listagg ln locate log log10 log2 lower lpad ltrim \
        make_date make_interval make_time make_timestamp makedate map map_keys map_values max \
        max_by md5 mean median mid min min_by minute mod mode month monthname months_between nchar \
        newid now nth_value ntile nullif nullifzero numeric nvarchar nvl nvl2 object_construct \
        octet_length parse_json patindex percent_rank percentile_cont percentile_disc pi position \
        pow power printf quantile quarter quote_ident quote_literal quotename radians rand random \
        rank regexp_contains regexp_count regexp_extract regexp_extract_all regexp_instr \
        regexp_like regexp_match regexp_matches regexp_replace regexp_split_to_array regexp_substr \
        regr_slope repeat replace replicate reverse right round row_number row_to_json rpad rtrim \
        safe_cast safe_divide schema_name sec_to_time second session_user sha1 sha2 sha256 sign \
        sin sinh skewness soundex space split split_part sqrt st_area st_asgeojson st_astext \
        st_buffer st_centroid st_contains st_distance st_dwithin st_envelope st_geomfromtext \
        st_intersects st_isvalid st_length st_makepoint st_point st_srid st_transform st_within \
        st_x st_y starts_with startswith stddev stddev_pop stddev_samp stdev stdevp str str_split \
        str_to_date strftime string_agg string_split string_to_array strpos strptime struct stuff \
        substr substring sum sysdate sysdatetime systimestamp sysutcdatetime tan tanh time \
        time_add time_bucket time_diff time_format time_to_sec time_trunc timediff timestamp \
        timestamp_add timestamp_diff timestamp_micros timestamp_millis timestamp_seconds \
        timestamp_sub timestamp_trunc timestampadd timestampdiff to_base64 to_char to_date to_hex \
        to_json to_json_string to_jsonb to_number to_timestamp to_unixtime to_varchar todate \
        todatetime tomonth tostartofday tostartofhour tostartofmonth tostring toyear translate \
        trim trunc truncate try_cast try_convert try_to_date try_to_number tuple typeof ucase uniq \
        uniqexact unix_timestamp upper user uuid uuid_generate_v4 var_pop var_samp varbinary \
        varchar variance version week weekday weekofyear width_bucket year zeroifnull";
    KNOWN.split_ascii_whitespace().any(|known| known == name)
}

pub(super) fn is_count(name: &str) -> bool {
    matches!(
        name,
        "count" | "count_big" | "countif" | "count_if" | "approx_count_distinct" | "regr_count"
    )
}

pub(super) fn is_known_table_function(name: &str) -> bool {
    matches!(
        name,
        "generate_series"
            | "range"
            | "unnest"
            | "flatten"
            | "numbers"
            | "string_split"
            | "json_each"
            | "json_tree"
            | "jsonb_each"
            | "json_each_text"
            | "jsonb_each_text"
            | "json_array_elements"
            | "jsonb_array_elements"
            | "json_array_elements_text"
            | "jsonb_array_elements_text"
            | "json_object_keys"
            | "jsonb_object_keys"
            | "regexp_split_to_table"
            | "openjson"
    )
}

#[cfg(test)]
mod tests {
    /// Every word inside the quotes of `name`'s body.
    fn listed(source: &str, name: &str) -> Vec<String> {
        let start = source.find(&format!("fn {name}(")).unwrap();
        let body = &source[start..];
        let body = &body[..body.find("\n}").unwrap()];
        body.split('"')
            .skip(1)
            .step_by(2)
            .flat_map(|text| text.split(|c: char| c == '\\' || c.is_whitespace()))
            .filter(|word| !word.is_empty())
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn the_copied_lists_are_those_of_the_masking_tracer() {
        let own = include_str!("functions.rs");
        let masking = include_str!("../masking/trace.rs");
        for (name, least) in [
            ("is_known_function", 100),
            ("is_count", 3),
            ("is_known_table_function", 5),
        ] {
            let copied = listed(own, name);
            assert!(copied.len() > least, "{name}");
            assert_eq!(copied, listed(masking, name), "{name}");
        }
    }
}
