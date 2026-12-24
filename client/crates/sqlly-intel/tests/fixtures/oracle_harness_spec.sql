CREATE OR REPLACE PACKAGE sqlly_harness_t1 AS
  c_label CONSTANT VARCHAR2(20) := 'default, (one)';
  g_total NUMBER;
  g_doc CLOB;
  SUBTYPE t_code IS PLS_INTEGER RANGE 1 .. 99;
  SUBTYPE t_free IS VARCHAR2;
  SUBTYPE t_must IS NUMBER NOT NULL;
  TYPE t_rec IS RECORD (id NUMBER, name VARCHAR2(30));
  TYPE t_tab IS TABLE OF t_rec INDEX BY PLS_INTEGER;
  TYPE t_list IS TABLE OF NUMBER;
  TYPE t_arr IS VARRAY(5) OF VARCHAR2(10);
  TYPE t_cur IS REF CURSOR;
  TYPE t_strong IS REF CURSOR RETURN sqlly_harness_t1_tab%ROWTYPE;
  CURSOR c_rows IS SELECT id, body FROM sqlly_harness_t1_tab;

  PROCEDURE nothing;
  PROCEDURE scalars(
    p_text IN VARCHAR2 DEFAULT c_label,
    p_fixed OUT CHAR,
    p_national IN OUT NVARCHAR2,
    p_code IN OUT t_code,
    p_free IN OUT t_free,
    p_must IN OUT t_must,
    p_count IN OUT SIMPLE_INTEGER,
    p_flag IN OUT BOOLEAN,
    p_date IN OUT DATE,
    p_ts IN OUT TIMESTAMP WITH TIME ZONE,
    p_wait IN OUT INTERVAL DAY TO SECOND,
    p_months OUT INTERVAL YEAR TO MONTH,
    p_raw IN OUT RAW,
    p_clob IN OUT NOCOPY CLOB,
    p_blob IN OUT NOCOPY BLOB,
    p_rowid OUT ROWID,
    p_xml OUT XMLTYPE,
    p_json OUT JSON,
    "Mixed Case" IN NUMBER);
  PROCEDURE composites(
    p_id IN sqlly_harness_t1_tab.id%TYPE,
    p_total OUT g_total%TYPE,
    p_doc OUT g_doc%TYPE,
    p_body OUT sqlly_harness_t1_tab.body%TYPE,
    p_row IN OUT sqlly_harness_t1_tab%ROWTYPE,
    p_cursor_row OUT c_rows%ROWTYPE,
    p_rec IN OUT t_rec,
    p_tab IN OUT t_tab,
    p_list OUT t_list,
    p_arr OUT t_arr,
    p_obj OUT sqlly_harness_t1_obj,
    p_odci OUT SYS.ODCINUMBERLIST,
    p_cur OUT t_cur,
    p_strong OUT t_strong,
    p_any OUT SYS_REFCURSOR);
  FUNCTION over(a NUMBER) RETURN VARCHAR2;
  FUNCTION over(a VARCHAR2) RETURN VARCHAR2;
  FUNCTION make_rec(p_id NUMBER := length(c_label)) RETURN t_rec;
  FUNCTION make_tab RETURN t_tab;
  FUNCTION is_ok(p_when DATE DEFAULT TO_DATE('2026-01-02', 'YYYY-MM-DD')) RETURN BOOLEAN;
  FUNCTION stream(p_rows NUMBER) RETURN SYS.ODCINUMBERLIST PIPELINED;
END sqlly_harness_t1;
/
