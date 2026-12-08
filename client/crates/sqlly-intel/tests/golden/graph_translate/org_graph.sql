CREATE PROPERTY GRAPH org.chart
  VERTEX TABLES (
    org.employee KEY (emp_id) LABEL employee PROPERTIES (emp_id, name, title, dept, salary)
  )
  EDGE TABLES (
    org.employee AS reports KEY (emp_id)
      SOURCE KEY (emp_id) REFERENCES employee (emp_id)
      DESTINATION KEY (manager_id) REFERENCES employee (emp_id)
      LABEL reports_to NO PROPERTIES
  );
